// src/app.rs — The application: command line, windows, and requests from other programs
use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gio, glib, Application};

use crate::config::{AppConfig, SessionState, XdgPaths};
use crate::runtime::RuntimeHub;
use crate::ui::context::AppContext;
use crate::ui::location::Location;
use crate::ui::pane::{resolve_target, Target};
use crate::ui::window::{windows, Start, ThunderWindow};

pub const APP_ID: &str = "org.thunder.FileManager";

/// How other programs ask a file manager to show something, such as "Show in folder" in a browser.
const FILE_MANAGER: &str = "org.freedesktop.FileManager1";
const FILE_MANAGER_PATH: &str = "/org/freedesktop/FileManager1";
const FILE_MANAGER_XML: &str = r#"
<node>
  <interface name="org.freedesktop.FileManager1">
    <method name="ShowFolders"><arg type="as" name="URIs" direction="in"/><arg type="s" name="StartupId" direction="in"/></method>
    <method name="ShowItems"><arg type="as" name="URIs" direction="in"/><arg type="s" name="StartupId" direction="in"/></method>
    <method name="ShowItemProperties"><arg type="as" name="URIs" direction="in"/><arg type="s" name="StartupId" direction="in"/></method>
  </interface>
</node>"#;

/// What the command line or another program asks for.
#[derive(Debug, Default)]
struct Request {
    /// Paths and addresses as they were given.
    targets: Vec<String>,
    /// The folder relative paths start from.
    cwd: PathBuf,
    /// Show the targets in tabs of the window in use.
    in_tab: bool,
    /// Show the folder that a target is in, with the target selected.
    select: bool,
    properties: bool,
    startup_id: Option<String>,
}

/// The tabs a request leads to, each with the items to select in it.
#[derive(Debug, Default, PartialEq)]
struct Places {
    tabs: Vec<(Location, Vec<PathBuf>)>,
    addresses: Vec<String>,
    problems: Vec<String>,
}

/// Finds out what the targets are. Reads the disk.
fn resolve(targets: &[String], cwd: &Path, select: bool, home_trash: &Path) -> Places {
    let mut places = Places::default();
    for text in targets {
        let (location, items) = match resolve_target(text, cwd, home_trash) {
            Ok(Target::Address(a)) => {
                places.addresses.push(a);
                continue;
            }
            Err(e) => {
                places.problems.push(e);
                continue;
            }
            Ok(Target::Place(l, items)) if !select || !items.is_empty() => (l, items),
            Ok(Target::Place(l, _)) => match l.parent(home_trash) {
                Some((up, child)) => (up, vec![child]),
                None => (l, Vec::new()),
            },
        };
        // Several files of one folder are selected together.
        match places.tabs.iter_mut().find(|(l, have)| *l == location && !have.is_empty() && !items.is_empty()) {
            Some((_, have)) => have.extend(items),
            None => places.tabs.push((location, items)),
        }
    }
    places
}

struct App {
    app: Application,
    ctx: AppContext,
}

impl App {
    /// Opens a window with the last session, or at home if that session is already open.
    fn show(&self) {
        let start = if windows().iter().any(|w| w.keeps_session) {
            let home = dirs::home_dir().unwrap_or_else(|| "/".into());
            Start::At(vec![Location::Dir(home)], Vec::new())
        } else {
            Start::Session
        };
        ThunderWindow::open(&self.app, &self.ctx, start);
    }

    fn window_in_use(&self) -> Option<ThunderWindow> {
        let all = windows();
        let active = self.app.active_window();
        all.iter().find(|w| active.as_ref() == Some(w.as_window())).or(all.last()).cloned()
    }

    fn handle(self: &Rc<Self>, request: Request) {
        let me = self.clone();
        // Keeps the program alive until the window is there. Taken right away, since the program
        // ends as soon as nothing holds it.
        let hold = self.app.hold();
        glib::spawn_future_local(async move {
            me.show_request(request).await;
            drop(hold);
        });
    }

    async fn show_request(&self, request: Request) {
        if request.targets.is_empty() {
            return match self.window_in_use().filter(|_| request.in_tab) {
                Some(w) => {
                    WidgetExt::activate_action(&w.window, "win.new-tab", None).ok();
                    w.window.present();
                }
                None => self.show(),
            };
        }
        let Request { targets, cwd, in_tab, select, properties, startup_id } = request;
        let trash = self.ctx.home_trash().to_path_buf();
        let found = self.ctx.blocking(move || resolve(&targets, &cwd, select, &trash)).await;
        let Places { tabs, addresses, problems } = found.unwrap_or_default();

        let first = tabs.first().map(|(_, items)| items.clone()).unwrap_or_default();
        let window = match self.window_in_use() {
            // Nothing to show is no reason for a new window.
            Some(w) if in_tab || (tabs.is_empty() && addresses.is_empty()) => {
                for (location, items) in tabs {
                    w.pane().new_tab(location, true);
                    w.pane().select_when_there(items);
                }
                w.window.present();
                w
            }
            _ => {
                let start = match tabs.is_empty() {
                    true => vec![Location::Dir(dirs::home_dir().unwrap_or_else(|| "/".into()))],
                    false => tabs.into_iter().map(|(l, _)| l).collect(),
                };
                ThunderWindow::open(&self.app, &self.ctx, Start::At(start, first.clone()))
            }
        };
        if let Some(id) = startup_id.filter(|id| !id.is_empty()) {
            window.window.set_startup_id(&id);
        }
        if properties {
            first.into_iter().for_each(|p| window.show_properties_of(p));
        }
        for a in addresses {
            window.open_address(a);
        }
        if !problems.is_empty() {
            window.toast(&problems.join("\n"));
        }
    }

    /// Answers "show this file" requests of other programs, unless another file manager does.
    fn serve_requests(self: &Rc<Self>) {
        let Some(connection) = self.app.dbus_connection() else { return };
        let node = gio::DBusNodeInfo::for_xml(FILE_MANAGER_XML).expect("the interface is valid");
        let interface = node.lookup_interface(FILE_MANAGER).expect("the interface is described");
        let me = self.clone();
        let registered = connection
            .register_object(FILE_MANAGER_PATH, &interface)
            .method_call(move |_, _, _, _, method, params, invocation| {
                let Some((targets, startup_id)) = params.get::<(Vec<String>, String)>() else {
                    return invocation.return_error(gio::IOErrorEnum::InvalidArgument, "Expected (as, s)");
                };
                let request = Request {
                    targets,
                    cwd: "/".into(),
                    select: method != "ShowFolders",
                    properties: method == "ShowItemProperties",
                    startup_id: Some(startup_id),
                    ..Default::default()
                };
                me.handle(request);
                invocation.return_value(None);
            })
            .build();
        if let Err(e) = registered {
            return eprintln!("thunder-fm: could not offer {FILE_MANAGER}: {e}");
        }
        // Asks the bus directly: `bus_own_name` of gio 0.22 aborts the program when the bus goes
        // away, as at logout. Without a flag, a running file manager keeps the name and Thunder
        // gets it when that one ends.
        connection.call(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            Some(&(FILE_MANAGER, 0u32).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
            |reply| {
                if let Err(e) = reply {
                    eprintln!("thunder-fm: could not offer {FILE_MANAGER}: {e}");
                }
            },
        );
    }

    /// Ends in good order when the desktop session ends.
    fn quit_on_signals(self: &Rc<Self>) {
        use tokio::signal::unix::{signal, SignalKind};
        let (tx, rx) = async_channel::bounded(1);
        for kind in [SignalKind::terminate(), SignalKind::interrupt(), SignalKind::hangup()] {
            let tx = tx.clone();
            self.ctx.runtime.spawn(async move {
                if let Ok(mut s) = signal(kind) {
                    s.recv().await;
                    let _ = tx.send(()).await;
                }
            });
        }
        let me = self.clone();
        glib::spawn_future_local(async move {
            if rx.recv().await.is_ok() {
                windows().iter().for_each(ThunderWindow::save_session);
                me.ctx.jobs.set_quitting();
                me.ctx.runtime.ops.cancel_all();
                me.app.quit();
            }
        });
    }
}

fn parse_command_line(line: &gio::ApplicationCommandLine) -> Request {
    let options = line.options_dict();
    let on = |name: &str| options.lookup::<bool>(name).ok().flatten().unwrap_or(false);
    let cwd = line.cwd().unwrap_or_else(|| "/".into());
    // Names that are not valid text can only be handed on as a file address.
    let as_text = |arg: std::ffi::OsString| {
        arg.into_string().unwrap_or_else(|raw| gio::File::for_path(cwd.join(raw)).uri().into())
    };
    Request {
        targets: line.arguments().into_iter().skip(1).filter(|a| a != "--").map(as_text).collect(),
        in_tab: on("tab") && !on("new-window"),
        select: on("select"),
        cwd,
        ..Default::default()
    }
}

/// Runs the program until its last window is closed.
pub fn run() -> glib::ExitCode {
    let app = Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE | gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let option = |name: &str, short: char, text: &str| {
        let short = glib::Char::try_from(short).expect("options are ASCII");
        app.add_main_option(name, short, glib::OptionFlags::NONE, glib::OptionArg::None, text, None);
    };
    option("new-window", 'n', "Open a new window (this is what happens without an option, too)");
    option("tab", 't', "Open in tabs of the window in use");
    option("select", 's', "Show the folder of each item, with the item selected");
    option("version", 'V', "Print the version");
    app.set_option_context_parameter_string(Some("[FOLDER, FILE OR ADDRESS…]"));
    app.set_option_context_summary(Some("Thunder, a file manager. Without arguments, it opens the folders of the last session."));
    app.connect_handle_local_options(|_, options| {
        if options.contains("version") {
            println!("Thunder {}", env!("CARGO_PKG_VERSION"));
            return std::ops::ControlFlow::Break(glib::ExitCode::SUCCESS);
        }
        std::ops::ControlFlow::Continue(())
    });

    let state: Rc<OnceCell<Rc<App>>> = Rc::default();
    let slot = state.clone();
    app.connect_startup(move |app| {
        gtk4::Window::set_default_icon_name("thunder-fm");
        let xdg = XdgPaths::resolve();
        let (cfg, problem) = AppConfig::load(&xdg);
        let session = SessionState::load_or_default(&xdg, &cfg);
        let runtime = RuntimeHub::new(cfg.thumbnail_config(&xdg), cfg.remote_timeout_ms);
        // Lets the main thread start background work from anywhere, for as long as it runs.
        std::mem::forget(Box::leak(Box::new(runtime.handle())).enter());
        let ctx = AppContext::new(runtime, xdg, cfg, session, problem.into_iter().collect());
        ctx.look.install();
        ctx.follow_jobs(app);
        ctx.follow_devices();
        ctx.watch_midnight();
        let me = Rc::new(App { app: app.clone(), ctx });
        me.serve_requests();
        me.quit_on_signals();
        slot.set(me).ok();
    });

    let slot = state.clone();
    let start = move |request: Request| {
        if let Some(me) = slot.get() {
            me.handle(request);
        }
    };
    let s = start.clone();
    app.connect_activate(move |_| s(Request::default()));
    let s = start.clone();
    app.connect_open(move |_, files, _| {
        s(Request { targets: files.iter().map(|f| f.uri().into()).collect(), cwd: "/".into(), ..Default::default() });
    });
    app.connect_command_line(move |_, line| {
        start(parse_command_line(line));
        glib::ExitCode::SUCCESS
    });

    let code = app.run();
    if let Some(me) = state.get() {
        me.ctx.remove_temp_dirs();
        me.ctx.runtime.finish(Duration::from_secs(3));
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_lead_to_folders_and_items() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir(dir.join("sub folder")).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        let go = |targets: &[&str], select| {
            resolve(&targets.iter().map(|t| t.to_string()).collect::<Vec<_>>(), dir, select, Path::new("/nowhere"))
        };
        let here = Location::Dir(dir.to_path_buf());
        let sub = Location::Dir(dir.join("sub folder"));

        assert_eq!(go(&["sub folder"], false).tabs, [(sub.clone(), vec![])]);
        let uri = format!("file://{}/sub%20folder", dir.display());
        assert_eq!(go(&[&uri], false).tabs, [(sub, vec![])]);
        assert_eq!(go(&["."], false).tabs, [(here.clone(), vec![])]);
        // Files are shown in their folder, all of them in one tab.
        assert_eq!(go(&["a.txt", "b.txt"], false).tabs, [(here.clone(), vec![dir.join("a.txt"), dir.join("b.txt")])]);
        assert_eq!(go(&["sub folder"], true).tabs, [(here, vec![dir.join("sub folder")])]);
        let other = go(&["sftp://host/x", "missing"], false);
        assert_eq!(other.addresses, ["sftp://host/x"]);
        assert_eq!((other.tabs.len(), other.problems.len()), (0, 1));
    }
}

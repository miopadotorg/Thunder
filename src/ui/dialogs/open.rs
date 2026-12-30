// src/ui/dialogs/open.rs — Choosing an application, and connecting to servers
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib, Box as GtkBox, Button, CheckButton, Entry, Label, Orientation, ScrolledWindow, Window};

use super::{button_row, dialog_window, label_left};
use crate::error::ThunderError;
use crate::fs::desktop;

// ---------------------------------------------------------------------------
// Open With… Dialog (installed applications + default for the type)
// ---------------------------------------------------------------------------

pub fn open_with_dialog(
    parent: Option<&Window>,
    files: Vec<PathBuf>,
    mime: String,
    on_toast: impl Fn(String) + 'static,
) {
    let what = match files.as_slice() {
        [one] => crate::fs::util::display_name(one),
        many => format!("{} files", many.len()),
    };
    let (win, root) = dialog_window(parent, &format!("Open {what} With"), 460);
    win.set_default_height(520);

    let search = super::search_entry("Search applications", &win);
    root.append(&search);

    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::Browse);
    // A click only selects, so that “Always use it” can still be ticked afterwards.
    list.set_activate_on_single_click(false);
    list.add_css_class("boxed-list");
    list.set_placeholder(Some(&Label::new(Some("No matching application"))));
    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&list));
    root.append(&scroll);

    let make_default = CheckButton::with_label(&format!(
        "Always use it for “{}” files",
        crate::fs::mime::type_description(&mime)
    ));
    root.append(&make_default);

    let apps = Rc::new(desktop::list_desktop_apps_sync(Some(&mime)));
    for app in apps.iter() {
        let row = GtkBox::new(Orientation::Horizontal, 10);
        row.set_margin_top(6);
        row.set_margin_bottom(6);
        row.set_margin_start(8);
        let icon = app.icon.as_deref().and_then(|i| gio::Icon::for_string(i).ok());
        let image = match &icon {
            Some(icon) => gtk4::Image::from_gicon(icon),
            None => gtk4::Image::from_icon_name("application-x-executable"),
        };
        image.set_pixel_size(28);
        row.append(&image);
        row.append(&label_left(&app.name));
        list.append(&row);
    }
    let count = |f: fn(&desktop::DesktopApp) -> bool| apps.iter().filter(|a| f(a)).count() as i32;
    let (defaults, recommended) = (count(|a| a.is_default), count(|a| a.recommended));
    list.set_header_func(move |row, _| {
        let title = match row.index() {
            0 if defaults > 0 => "Default",
            i if i == defaults && recommended > defaults => "Recommended",
            i if i == recommended => "Other applications",
            _ => return row.set_header(None::<&gtk4::Widget>),
        };
        let l = label_left(title);
        l.add_css_class("dim-label");
        l.set_margin_top(8);
        l.set_margin_bottom(2);
        l.set_margin_start(8);
        row.set_header(Some(&l));
    });
    {
        let (apps, entry) = (apps.clone(), search.downgrade());
        list.set_filter_func(move |row| {
            let q = entry.upgrade().map(|e| e.text().to_lowercase()).unwrap_or_default();
            apps.get(row.index() as usize).is_some_and(|a| a.name.to_lowercase().contains(&q))
        });
    }

    let launch = {
        let (win, make_default, apps) = (win.clone(), make_default.clone(), apps.clone());
        Rc::new(move |index: i32| {
            let Some(app) = apps.get(index.max(0) as usize) else { return };
            let ctx = WidgetExt::display(&win).app_launch_context();
            let started = desktop::find_app(&app.desktop_id)
                .ok_or_else(|| ThunderError::Op(format!("{} is no longer installed", app.name)))
                .and_then(|info| desktop::launch(&info, &files, Some(ctx.upcast_ref())));
            let result = match started {
                Ok(()) if make_default.is_active() => desktop::set_default_app_for_mime(&app.desktop_id, &mime),
                other => other,
            };
            if let Err(e) = result {
                on_toast(e.to_string());
            }
            win.close();
        })
    };

    let buttons = button_row();
    let cancel = Button::with_label("Cancel");
    let open = Button::with_label("Open");
    open.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&open);
    root.append(&buttons);

    let selected_index = {
        let list = list.clone();
        move || list.selected_row().filter(|r| r.is_child_visible()).map_or(-1, |r| r.index())
    };
    let sync_button = {
        let (open, selected_index) = (open.clone(), selected_index.clone());
        move || open.set_sensitive(selected_index() >= 0)
    };
    {
        let sync = sync_button.clone();
        list.connect_row_selected(move |_, _| sync());
    }
    {
        let list = list.clone();
        search.connect_search_changed(move |_| {
            list.invalidate_filter();
            let mut i = 0;
            // Keep a visible row selected, so that Enter opens what is on screen.
            while let Some(row) = list.row_at_index(i) {
                if row.is_child_visible() {
                    list.select_row(Some(&row));
                    break;
                }
                i += 1;
            }
            sync_button();
        });
    }
    {
        // The arrow keys choose an application while the search field keeps the focus.
        let (list, keys) = (list.clone(), gtk4::EventControllerKey::new());
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| {
            let step = match key {
                gtk4::gdk::Key::Down | gtk4::gdk::Key::KP_Down => 1,
                gtk4::gdk::Key::Up | gtk4::gdk::Key::KP_Up => -1,
                _ => return glib::Propagation::Proceed,
            };
            let mut i = list.selected_row().map_or(-1, |r| r.index()) + step;
            while let Some(row) = list.row_at_index(i) {
                if row.is_child_visible() {
                    list.select_row(Some(&row));
                    show_row(&row);
                    break;
                }
                i += step;
            }
            glib::Propagation::Stop
        });
        search.add_controller(keys);
    }
    {
        let l = launch.clone();
        list.connect_row_activated(move |_, row| l(row.index()));
    }
    {
        let (l, sel) = (launch.clone(), selected_index.clone());
        search.connect_activate(move |_| {
            if sel() >= 0 {
                l(sel());
            }
        });
    }
    open.connect_clicked(move |_| launch(selected_index()));
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    list.select_row(list.row_at_index(0).as_ref());
    win.present();
    search.grab_focus();
}

// ---------------------------------------------------------------------------
// Connect to Server Dialog (GVfs: sftp://, smb://, nfs://, ftp://, davs://)
// ---------------------------------------------------------------------------

/// Asks for a server address, connects to it (asking for a password when needed) and calls
/// `on_mounted` with the folder where the server shows up.
pub fn open_connect_server_dialog(
    parent: Option<&Window>,
    initial: &str,
    on_mounted: impl Fn(PathBuf) + 'static,
) {
    let (win, root) = dialog_window(parent, "Connect to Server", 460);
    let hint = label_left("Examples: sftp://user@host/path  •  smb://server/share  •  davs://host/path");
    hint.add_css_class("dim-label");
    hint.set_wrap(true);
    root.append(&hint);

    let entry = Entry::new();
    entry.set_placeholder_text(Some("sftp://server/path"));
    entry.set_text(initial);
    root.append(&entry);

    let status = label_left("");
    status.set_wrap(true);
    status.set_visible(false);
    root.append(&status);

    let buttons = button_row();
    let cancel = Button::with_label("Cancel");
    let connect = Button::with_label("Connect");
    connect.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&connect);
    root.append(&buttons);

    let on_mounted = Rc::new(on_mounted);
    let start = {
        let (win, entry, connect, status) = (win.clone(), entry.clone(), connect.clone(), status.clone());
        Rc::new(move || {
            let uri = entry.text().trim().to_string();
            if uri.is_empty() || !connect.is_sensitive() {
                return;
            }
            status.set_visible(true);
            if !uri.contains("://") {
                return status.set_text("The address must start with a protocol, such as sftp:// or smb://");
            }
            status.set_text("Connecting…");
            connect.set_sensitive(false);
            let (win, connect, status, on_mounted) = (win.clone(), connect.clone(), status.clone(), on_mounted.clone());
            glib::spawn_future_local(async move {
                match mount_uri(Some(&win), &uri).await {
                    // Cancelled while it was connecting.
                    Ok(_) if !win.is_visible() => {}
                    Ok(path) => {
                        win.close();
                        on_mounted(path);
                    }
                    Err(message) => {
                        status.set_text(&message);
                        connect.set_sensitive(true);
                    }
                }
            });
        })
    };
    {
        let s = start.clone();
        entry.connect_activate(move |_| s());
    }
    connect.connect_clicked(move |_| start());
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    win.present();
    entry.grab_focus();
}

/// Mounts `uri` through GVfs and returns the local folder that shows it.
pub async fn mount_uri(parent: Option<&Window>, uri: &str) -> Result<PathBuf, String> {
    let file = gio::File::for_uri(uri);
    let ask = gtk4::MountOperation::new(parent);
    match file.mount_enclosing_volume_future(gio::MountMountFlags::NONE, Some(&ask)).await {
        Ok(()) => {}
        Err(e) if e.matches(gio::IOErrorEnum::AlreadyMounted) => {}
        Err(e) if e.matches(gio::IOErrorEnum::NotSupported) => {
            return Err("This kind of address needs GVfs. Install gvfs and gvfs-backends.".into());
        }
        Err(e) => return Err(e.message().to_string()),
    }
    // The file made before mounting may not know its local path yet.
    gio::File::for_uri(uri)
        .path()
        .ok_or_else(|| "Connected, but the server is not available as a folder. Install gvfs-fuse.".into())
}

/// Scrolls the list so that a row can be seen.
fn show_row(row: &gtk4::ListBoxRow) {
    let Some(scroll) = row.ancestor(ScrolledWindow::static_type()).and_downcast::<ScrolledWindow>() else { return };
    let Some(list) = row.parent() else { return };
    if let Some(b) = row.compute_bounds(&list) {
        scroll.vadjustment().clamp_page(f64::from(b.y()), f64::from(b.y() + b.height()));
    }
}

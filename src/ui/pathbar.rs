// src/ui/pathbar.rs — Breadcrumbs, and a field for paths, addresses and :commands
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gdk, glib, Align, Box as GtkBox, Button, Entry, EventControllerKey, Label, Orientation, ScrolledWindow, Stack};

use crate::fs::scanner::complete_path_prefix;
use crate::fs::util::display_name;
use crate::ui::context::AppContext;
use crate::ui::dnd;
use crate::ui::location::Location;

#[derive(Debug, Clone)]
pub enum PathBarAction {
    /// A breadcrumb was clicked.
    Go(Location),
    /// Text was entered.
    Typed(String),
    /// A line starting with ":" was entered, given without the colon.
    Command(String),
    /// Editing ended; the files should get the keyboard back.
    Leave,
}

pub struct Inner {
    ctx: AppContext,
    pub widget: GtkBox,
    stack: Stack,
    crumbs: GtkBox,
    scroll: ScrolledWindow,
    entry: Entry,
    location: RefCell<Location>,
    /// Matches for the text typed so far, and which of them is shown.
    completions: RefCell<(Vec<String>, usize)>,
    completing: Cell<bool>,
    on_action: Box<dyn Fn(PathBarAction)>,
}

#[derive(Clone, glib::Downgrade)]
pub struct PathBar(Rc<Inner>);

impl std::ops::Deref for PathBar {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl PathBar {
    pub fn new(ctx: &AppContext, location: Location, on_action: impl Fn(PathBarAction) + 'static) -> Self {
        let widget = GtkBox::new(Orientation::Horizontal, 4);
        widget.set_hexpand(true);
        widget.add_css_class("thunder-pathbar-pill");

        let crumbs = GtkBox::new(Orientation::Horizontal, 2);
        crumbs.set_valign(Align::Center);
        let scroll = ScrolledWindow::builder()
            .hexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::External)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .child(&crumbs)
            .build();
        let entry = Entry::builder()
            .hexpand(true)
            .placeholder_text("Path, address or :command — Tab completes, Esc cancels")
            .build();
        entry.add_css_class("flat");

        let stack = Stack::new();
        stack.set_hexpand(true);
        stack.add_named(&scroll, Some("crumbs"));
        stack.add_named(&entry, Some("edit"));
        widget.append(&stack);

        let edit = Button::from_icon_name("document-edit-symbolic");
        edit.set_tooltip_text(Some(&ctx.keys.tooltip("Type a path", "edit-path")));
        edit.set_has_frame(false);
        edit.set_focus_on_click(false);
        widget.append(&edit);

        let bar = Self(Rc::new(Inner {
            ctx: ctx.clone(),
            widget,
            stack,
            crumbs,
            scroll,
            entry,
            location: RefCell::new(location.clone()),
            completions: RefCell::default(),
            completing: Cell::new(false),
            on_action: Box::new(on_action),
        }));

        edit.connect_clicked(glib::clone!(
            #[weak]
            bar,
            move |_| if bar.is_editing() { bar.leave() } else { bar.edit(None) }
        ));
        // A click beside the last breadcrumb starts editing, as in other file managers.
        let click = gtk4::GestureClick::new();
        click.connect_released(glib::clone!(
            #[weak]
            bar,
            move |_, _, _, _| bar.edit(None)
        ));
        bar.scroll.add_controller(click);

        bar.entry.connect_activate(glib::clone!(
            #[weak]
            bar,
            move |e| {
                let text = e.text().to_string();
                bar.show_crumbs();
                match text.trim_start().strip_prefix(':') {
                    Some(cmd) => (bar.on_action)(PathBarAction::Command(cmd.trim().to_string())),
                    None if text.trim().is_empty() => {}
                    None => (bar.on_action)(PathBarAction::Typed(text)),
                }
                (bar.on_action)(PathBarAction::Leave);
            }
        ));
        bar.entry.connect_changed(glib::clone!(
            #[weak]
            bar,
            move |_| if !bar.completing.get() {
                bar.completions.take();
            }
        ));
        let keys = EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak]
            bar,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, mods| match key {
                gdk::Key::Escape => {
                    bar.leave();
                    glib::Propagation::Stop
                }
                gdk::Key::Tab | gdk::Key::ISO_Left_Tab if !mods.contains(gdk::ModifierType::CONTROL_MASK) => {
                    bar.complete(key == gdk::Key::ISO_Left_Tab);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        ));
        bar.entry.add_controller(keys);
        bar.set_location(&location);
        bar
    }

    pub fn is_editing(&self) -> bool {
        self.stack.visible_child_name().as_deref() == Some("edit")
    }

    fn show_crumbs(&self) {
        self.stack.set_visible_child_name("crumbs");
    }

    fn leave(&self) {
        self.show_crumbs();
        (self.on_action)(PathBarAction::Leave);
    }

    /// Opens the text field with the current path, or with `text` and the cursor behind it.
    pub fn edit(&self, text: Option<&str>) {
        let current = self.location.borrow().display();
        self.entry.set_text(text.unwrap_or(&current));
        self.stack.set_visible_child_name("edit");
        self.entry.grab_focus();
        if text.is_some() {
            self.entry.set_position(-1);
        } else {
            self.entry.select_region(0, -1);
        }
    }

    fn complete(&self, backwards: bool) {
        {
            let mut c = self.completions.borrow_mut();
            let n = c.0.len();
            if n > 1 {
                c.1 = (c.1 + if backwards { n - 1 } else { 1 }) % n;
                let text = c.0[c.1].clone();
                drop(c);
                return self.show_completion(&text);
            }
        }
        let typed = self.entry.text().to_string();
        if typed.starts_with(':') || typed.contains("://") {
            return;
        }
        let base = self.location.borrow().nearest_folder();
        let prefix = match typed.as_str() {
            "~" => "~/".to_string(),
            t if t.starts_with('/') || t.starts_with("~/") => t.to_string(),
            t => format!("{}/{t}", base.to_string_lossy().trim_end_matches('/')),
        };
        let bar = self.clone();
        glib::spawn_future_local(async move {
            let Ok(found) = bar.ctx.runtime.spawn(complete_path_prefix(prefix, 100)).await else { return };
            // The user may have typed on, or left.
            if bar.entry.text() != typed || !bar.is_editing() {
                return;
            }
            let Some(first) = found.first().cloned() else { return bar.entry.error_bell() };
            // First as far as all matches agree, then one after the other.
            let common = common_prefix(&found);
            if found.len() > 1 && common.chars().count() > crate::fs::scanner::expand_tilde(&typed).chars().count() {
                return bar.show_completion(&common);
            }
            // With a single match there is nothing to cycle through: the next Tab looks inside it.
            bar.completions.replace(if found.len() > 1 { (found, 0) } else { Default::default() });
            bar.show_completion(&first);
        });
    }

    fn show_completion(&self, text: &str) {
        self.completing.set(true);
        self.entry.set_text(text);
        self.entry.set_position(-1);
        self.completing.set(false);
    }

    pub fn set_location(&self, location: &Location) {
        self.location.replace(location.clone());
        self.show_crumbs();
        while let Some(c) = self.crumbs.first_child() {
            self.crumbs.remove(&c);
        }
        let steps = crumbs(location, dirs::home_dir().as_deref());
        let last = steps.len() - 1;
        for (i, (label, target)) in steps.into_iter().enumerate() {
            if i > 0 {
                let sep = Label::new(Some("›"));
                sep.add_css_class("dim-label");
                self.crumbs.append(&sep);
            }
            let button = match label.as_str() {
                "/" => Button::from_icon_name("drive-harddisk-symbolic"),
                "~" => Button::from_icon_name("user-home-symbolic"),
                _ if target == Location::Trash => Button::from_icon_name("user-trash-symbolic"),
                _ => Button::new(),
            };
            if button.child().is_none() {
                let l = Label::new(Some(&label));
                l.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
                l.set_max_width_chars(28);
                button.set_child(Some(&l));
            }
            button.add_css_class("thunder-breadcrumb-btn");
            if i == last {
                button.add_css_class("thunder-breadcrumb-current");
            }
            button.set_focus_on_click(false);
            button.set_tooltip_text(Some(&target.display()));
            if let Some(dir) = target.folder().map(Path::to_path_buf) {
                let dest = dir.clone();
                button.add_controller(dnd::drop_target(&self.ctx, move |_, _, _| Some(dnd::Dest::Folder(dest.clone()))));
            }
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = bar)]
                self,
                move |_| (bar.on_action)(PathBarAction::Go(target.clone()))
            ));
            self.crumbs.append(&button);
        }
        // Keep the end of a long path in view.
        let adj = self.scroll.hadjustment();
        glib::idle_add_local_once(move || adj.set_value(adj.upper()));
    }
}

fn common_prefix(all: &[String]) -> String {
    let mut out: Vec<char> = all.first().map(|s| s.chars().collect()).unwrap_or_default();
    for s in all {
        let same = out.iter().zip(s.chars()).take_while(|(a, b)| **a == *b).count();
        out.truncate(same);
    }
    out.into_iter().collect()
}

/// The way to a location, as labels and what each of them opens.
fn crumbs(location: &Location, home: Option<&Path>) -> Vec<(String, Location)> {
    let folder = match location {
        Location::Trash => return vec![("Trash".into(), Location::Trash)],
        Location::Dir(p) => p.clone(),
        Location::Archive { file, .. } => file.parent().map(PathBuf::from).unwrap_or_default(),
    };
    let start = home.filter(|h| folder.starts_with(h) && *h != Path::new("/"));
    let mut out: Vec<(String, Location)> = folder
        .ancestors()
        .take_while(|p| start.is_none_or(|h| p.starts_with(h)))
        .map(|p| {
            let label = if Some(p) == start { "~".into() } else if p.parent().is_none() { "/".into() } else { display_name(p) };
            (label, Location::Dir(p.to_path_buf()))
        })
        .collect();
    out.reverse();
    if let Location::Archive { file, inner } = location {
        out.push((display_name(file), Location::Archive { file: file.clone(), inner: String::new() }));
        for (i, _) in inner.match_indices('/').chain((!inner.is_empty()).then_some((inner.len(), ""))) {
            let path = &inner[..i];
            let label = path.rsplit('/').next().unwrap_or(path).to_string();
            out.push((label, Location::Archive { file: file.clone(), inner: path.to_string() }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(l: Location) -> Vec<String> {
        crumbs(&l, Some(Path::new("/home/u"))).into_iter().map(|c| c.0).collect()
    }

    #[test]
    fn breadcrumbs_start_at_home_or_root() {
        assert_eq!(labels(Location::Dir("/home/u/a/b".into())), ["~", "a", "b"]);
        assert_eq!(labels(Location::Dir("/home".into())), ["/", "home"]);
        assert_eq!(labels(Location::Dir("/".into())), ["/"]);
        assert_eq!(labels(Location::Trash), ["Trash"]);
    }

    #[test]
    fn breadcrumbs_lead_into_archives() {
        let l = Location::Archive { file: "/x/y.zip".into(), inner: "one/two".into() };
        let all = crumbs(&l, None);
        assert_eq!(all.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["/", "x", "y.zip", "one", "two"]);
        assert_eq!(all[3].1, Location::Archive { file: "/x/y.zip".into(), inner: "one".into() });
        assert_eq!(all[4].1, l);
    }

    #[test]
    fn completion_stops_where_matches_differ() {
        let all = ["/a/photos/".to_string(), "/a/phone.txt".into()];
        assert_eq!(common_prefix(&all), "/a/pho");
    }
}

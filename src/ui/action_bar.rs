// src/ui/action_bar.rs — The commands that fit what is selected, with their keys
use std::cell::RefCell;

use gtk4::prelude::*;
use gtk4::{glib, Box as GtkBox, Button, Label, Orientation, ScrolledWindow};

use crate::ui::context::AppContext;
use crate::ui::location::Location;

/// What the bar needs to know to choose its commands.
pub struct Situation<'a> {
    pub location: &'a Location,
    pub selected: usize,
    /// Everything selected is an archive.
    pub archives: bool,
    pub split: bool,
    pub searching: bool,
    pub can_undo: bool,
}

type Item = (&'static str, &'static str);

/// Commands as `(label, action)`, the most useful ones first: the last ones are left out when
/// the window is narrow.
pub fn commands(s: &Situation) -> Vec<Item> {
    let mut list: Vec<Item> = Vec::new();
    let any = s.selected > 0;
    match s.location {
        Location::Trash if any => list.extend([("Restore", "restore"), ("Delete Permanently", "delete"), ("Properties", "properties")]),
        Location::Trash => list.push(("Empty Trash", "empty-trash")),
        Location::Archive { .. } => {
            if any {
                list.extend([("Open", "open"), ("Extract Selected To…", "extract-selected"), ("Copy", "copy")]);
            }
            list.push(("Extract All Here", "extract"));
        }
        Location::Dir(_) if any => {
            if s.archives {
                list.push(("Extract Here", "extract"));
            }
            if s.searching && s.selected == 1 {
                list.push(("Show in Its Folder", "show-in-folder"));
            }
            if s.split {
                list.extend([("Copy Across", "copy-to-other-pane"), ("Move Across", "move-to-other-pane")]);
            }
            list.extend([
                (if s.selected == 1 { "Rename" } else { "Rename All" }, "rename"),
                ("Copy", "copy"),
                ("Cut", "cut"),
                ("Trash", "trash"),
                ("To Shelf", "shelve"),
                ("Properties", "properties"),
            ]);
        }
        Location::Dir(_) => {
            list.extend([("New Folder", "new-folder"), ("Paste", "paste")]);
            if s.can_undo {
                list.push(("Undo", "undo"));
            }
            list.extend([("Filter", "filter"), ("Terminal", "terminal"), ("Two Panes", "split")]);
        }
    }
    list
}

pub struct ActionBar {
    pub widget: ScrolledWindow,
    ctx: AppContext,
    buttons: GtkBox,
    shown: RefCell<Vec<Item>>,
}

impl ActionBar {
    pub fn new(ctx: &AppContext) -> Self {
        let buttons = GtkBox::new(Orientation::Horizontal, 0);
        // Only used so that the commands may be wider than the window.
        let widget = ScrolledWindow::builder()
            .hexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::External)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .child(&buttons)
            .build();
        let b = buttons.clone();
        widget.hadjustment().connect_page_size_notify(move |a| {
            let (b, width) = (b.clone(), a.page_size() as i32);
            glib::idle_add_local_once(move || fit(&b, width));
        });
        Self { widget, ctx: ctx.clone(), buttons, shown: RefCell::default() }
    }

    pub fn show(&self, list: Vec<Item>) {
        if *self.shown.borrow() == list {
            return;
        }
        while let Some(c) = self.buttons.first_child() {
            self.buttons.remove(&c);
        }
        for (label, action) in &list {
            let content = GtkBox::new(Orientation::Horizontal, 6);
            if let Some(key) = self.ctx.keys.accels(action).first() {
                content.append(&Label::builder().label(key.label()).css_classes(["thunder-key"]).build());
            }
            content.append(&Label::new(Some(label)));
            let b = Button::builder().child(&content).focus_on_click(false).build();
            b.add_css_class("thunder-action");
            b.set_action_name(Some(&format!("win.{action}")));
            self.buttons.append(&b);
        }
        self.shown.replace(list);
        fit(&self.buttons, self.widget.hadjustment().page_size() as i32);
    }
}

/// Leaves out the last commands if there is no room for them, instead of cutting one in half.
fn fit(buttons: &GtkBox, width: i32) {
    if width <= 1 {
        return;
    }
    let mut room = width;
    let mut next = buttons.first_child();
    while let Some(b) = next {
        b.set_visible(true);
        room -= b.measure(Orientation::Horizontal, -1).1;
        b.set_visible(room >= 0);
        next = b.next_sibling();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_follow_the_selection() {
        let here = Location::Dir("/a".into());
        let mut s = Situation { location: &here, selected: 0, archives: false, split: false, searching: false, can_undo: false };
        let has = |s: &Situation, action: &str| commands(s).iter().any(|c| c.1 == action);
        assert!(has(&s, "new-folder") && !has(&s, "trash") && !has(&s, "undo"));
        s.selected = 2;
        assert!(has(&s, "trash") && !has(&s, "new-folder") && !has(&s, "extract"));
        (s.archives, s.split) = (true, true);
        assert_eq!(commands(&s)[0].1, "extract");
        assert!(has(&s, "copy-to-other-pane"));
        s.location = &Location::Trash;
        assert!(has(&s, "restore") && !has(&s, "rename"));
    }

    #[test]
    fn every_command_exists() {
        let known = |a: &str| crate::ui::keys::COMMANDS.iter().any(|c| c.action == a) || ["extract-selected", "show-in-folder"].contains(&a);
        let archive = Location::Archive { file: "/a.zip".into(), inner: String::new() };
        for location in [Location::Dir("/a".into()), Location::Trash, archive] {
            for selected in [0, 1, 2] {
                let s = Situation { location: &location, selected, archives: true, split: true, searching: true, can_undo: true };
                assert!(commands(&s).iter().all(|c| known(c.1)));
            }
        }
    }
}

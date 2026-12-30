// src/ui/dialogs/mod.rs — Dialogs and the parts they share
mod actions;
mod archive;
mod jobs;
mod open;
mod properties;
mod rename;

pub use actions::open_custom_actions_dialog;
pub use archive::ask_archive;
pub use jobs::{open_conflict_dialog, open_error_dialog, progress, JobsPanel};
pub use open::{mount_uri, open_connect_server_dialog, open_with_dialog};
pub use properties::open_properties_dialog;
pub use rename::open_bulk_renamer;

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    glib, Align, Box as GtkBox, Button, Entry, Grid, Label, Orientation, ScrolledWindow, SearchEntry, Window,
};

use crate::fs::renamer::is_valid_name;
use crate::fs::util::split_name;
use crate::ui::context::AppContext;
use crate::ui::keys::{Accel, COMMANDS};

/// An empty modal dialog that closes with Escape, and the box to fill.
pub fn dialog_window(parent: Option<&Window>, title: &str, width: i32) -> (Window, GtkBox) {
    let win = Window::builder().title(title).modal(true).default_width(width).build();
    if let Some(p) = parent {
        win.set_transient_for(Some(p));
        win.set_destroy_with_parent(true);
    }
    win.add_css_class("thunder-dialog");
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(18);
    root.set_margin_bottom(18);
    // A window is never lower than its texts need when it is as narrow as possible.
    root.set_width_request(width - 36);
    win.set_child(Some(&root));
    let keys = gtk4::EventControllerKey::new();
    let w = win.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key != gtk4::gdk::Key::Escape {
            return glib::Propagation::Proceed;
        }
        if let Some(w) = w.upgrade() {
            w.close();
        }
        glib::Propagation::Stop
    });
    win.add_controller(keys);
    (win, root)
}

/// A search field that closes its dialog with Escape, which it would keep for itself otherwise.
fn search_entry(hint: &str, dialog: &Window) -> SearchEntry {
    let search = SearchEntry::builder().placeholder_text(hint).build();
    search.connect_stop_search(glib::clone!(
        #[weak]
        dialog,
        move |_| dialog.close()
    ));
    search
}

pub fn button_row() -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.set_halign(Align::End);
    row.set_margin_top(4);
    row
}

pub fn label_left(text: &str) -> Label {
    Label::builder().label(text).xalign(0.0).build()
}

pub fn label_bold(text: &str) -> Label {
    let l = label_left(text);
    l.add_css_class("heading");
    l
}

fn label_dim(text: &str) -> Label {
    let l = label_left(text);
    l.add_css_class("dim-label");
    l
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    Suggested,
    Destructive,
}

impl Style {
    pub fn apply(self, b: &Button) {
        match self {
            Style::Plain => {}
            Style::Suggested => b.add_css_class("suggested-action"),
            Style::Destructive => b.add_css_class("destructive-action"),
        }
    }
}

/// Asks a question and gives the number of the button that was pressed. Closing the dialog, or
/// pressing its Cancel button, gives none. The last button is the default.
pub async fn choose(parent: Option<&Window>, title: &str, text: &str, buttons: &[(&str, Style)]) -> Option<usize> {
    choose_from(parent, title, text, buttons, buttons.len().checked_sub(1)).await
}

/// Like `choose`, but Enter presses the button with the number `default`, or else Cancel.
pub async fn choose_from(
    parent: Option<&Window>,
    title: &str,
    text: &str,
    buttons: &[(&str, Style)],
    default: Option<usize>,
) -> Option<usize> {
    let (win, root) = dialog_window(parent, title, 420);
    win.set_resizable(false);
    root.append(&Label::builder().label(title).xalign(0.0).wrap(true).css_classes(["title-4"]).build());
    if !text.is_empty() {
        root.append(&Label::builder().label(text).xalign(0.0).wrap(true).max_width_chars(56).build());
    }
    let (tx, rx) = async_channel::bounded(1);
    let row = button_row();
    let cancel = Button::with_label("Cancel");
    cancel.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| win.close()
    ));
    row.append(&cancel);
    let mut focus = cancel;
    for (i, (label, style)) in buttons.iter().enumerate() {
        let b = Button::with_label(label);
        style.apply(&b);
        let tx = tx.clone();
        b.connect_clicked(glib::clone!(
            #[weak]
            win,
            move |_| {
                let _ = tx.try_send(i);
                win.close();
            }
        ));
        row.append(&b);
        if default == Some(i) {
            focus = b;
        }
    }
    root.append(&row);
    // The question also ends when the window goes away in another way.
    win.connect_destroy(move |_| {
        tx.close();
    });
    win.present();
    focus.grab_focus();
    rx.recv().await.ok()
}

pub async fn confirm(parent: Option<&Window>, title: &str, text: &str, ok: &str, style: Style) -> bool {
    choose(parent, title, text, &[(ok, style)]).await.is_some()
}

/// What `ask_name` starts with and accepts.
pub struct NamePrompt<'a> {
    pub title: &'a str,
    pub initial: &'a str,
    pub ok: &'a str,
    /// The whole name is selected at first, and not only the part before the extension.
    pub whole: bool,
    /// Whether an item with this name is already there.
    pub taken: Box<dyn Fn(&str) -> bool>,
}

/// Asks for a file name and only accepts one that can be used.
pub async fn ask_name(parent: Option<&Window>, prompt: NamePrompt<'_>) -> Option<String> {
    let (win, root) = dialog_window(parent, prompt.title, 440);
    win.set_resizable(false);
    root.append(&label_bold(prompt.title));
    let entry = Entry::builder().text(prompt.initial).width_chars(44).build();
    root.append(&entry);
    let problem = label_dim("");
    problem.set_wrap(true);
    root.append(&problem);
    let row = button_row();
    let cancel = Button::with_label("Cancel");
    let ok = Button::with_label(prompt.ok);
    Style::Suggested.apply(&ok);
    row.append(&cancel);
    row.append(&ok);
    root.append(&row);

    let check = {
        let (initial, taken) = (prompt.initial.to_string(), prompt.taken);
        move |name: &str| -> Result<(), &'static str> {
            match name {
                "" => Err(""),
                "." | ".." => Err("This name has a special meaning and cannot be used"),
                n if n.contains('/') => Err("A name cannot contain a slash"),
                n if n.len() > 255 => Err("This name is too long"),
                n if !is_valid_name(n) => Err("This name cannot be used"),
                n if n != initial && taken(n) => Err("There is already an item with this name"),
                _ => Ok(()),
            }
        }
    };
    let update = glib::clone!(
        #[weak]
        ok,
        #[weak]
        problem,
        move |e: &Entry| {
            let result = check(&e.text());
            ok.set_sensitive(result.is_ok());
            problem.set_text(result.err().unwrap_or(match e.text() {
                t if t.starts_with('.') => "Items whose name starts with a dot are hidden",
                t if t.trim() != t => "The name starts or ends with a space",
                _ => "",
            }));
        }
    );
    update(&entry);
    entry.connect_changed(update);

    let (tx, rx) = async_channel::bounded(1);
    ok.connect_clicked(glib::clone!(
        #[weak]
        win,
        #[weak]
        entry,
        #[strong]
        tx,
        move |_| {
            let _ = tx.try_send(entry.text().to_string());
            win.close();
        }
    ));
    entry.connect_activate(glib::clone!(
        #[weak]
        ok,
        move |_| if ok.is_sensitive() {
            ok.emit_clicked();
        }
    ));
    cancel.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| win.close()
    ));
    win.connect_destroy(move |_| {
        tx.close();
    });
    win.present();
    entry.grab_focus();
    let end = if prompt.whole {
        -1
    } else {
        split_name(prompt.initial.as_ref(), false).0.to_string_lossy().chars().count() as i32
    };
    entry.select_region(0, end);
    rx.recv().await.ok()
}

/// Lists all key combinations as they are configured.
pub fn open_shortcuts_dialog(ctx: &AppContext, parent: Option<&Window>) {
    let (win, root) = dialog_window(parent, "Keyboard Shortcuts", 560);
    win.set_default_height(640);
    let search = search_entry("Search", &win);
    root.append(&search);
    let list = GtkBox::new(Orientation::Vertical, 6);
    list.set_margin_end(12);
    root.append(&ScrolledWindow::builder().vexpand(true).child(&list).build());
    let note = label_dim("Change them in the [shortcuts] section of thunder.toml. Custom actions have their own.");
    note.set_wrap(true);
    root.append(&note);

    let mut groups: Vec<(&str, Vec<(String, String)>)> = Vec::new();
    for c in COMMANDS {
        let keys: Vec<String> = ctx.keys.accels(c.action).iter().map(Accel::label).collect();
        let row = (c.label.to_string(), keys.join("  or  "));
        match groups.last_mut() {
            Some((g, rows)) if *g == c.group => rows.push(row),
            _ => groups.push((c.group, vec![row])),
        }
    }
    let own: Vec<_> = ctx
        .actions
        .borrow()
        .iter()
        .filter_map(|a| Some((a.name.clone(), Accel::parse(a.shortcut.as_deref()?)?.label())))
        .collect();
    groups.push(("Custom actions", own));
    let fixed = [
        ("Go to a tab by its number", "Alt+1 … Alt+9"),
        ("Find an item by its first letters", "type them"),
        ("Close the filter or clear the selection", "Escape"),
        ("Run a command, such as :sort size desc", ": (in the path field or with Vim keys)"),
        ("Vim keys: move", "h  j  k  l"),
        ("Vim keys: first and last item", "g   G"),
        ("Vim keys: filter", "/"),
    ];
    groups.push(("More", fixed.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()));

    let fill = Rc::new(glib::clone!(
        #[weak]
        list,
        move |query: &str| {
            while let Some(c) = list.first_child() {
                list.remove(&c);
            }
            for (group, rows) in &groups {
                let grid = Grid::builder().row_spacing(6).column_spacing(24).margin_bottom(10).build();
                let matching = rows.iter().filter(|(a, b)| {
                    query.is_empty() || a.to_lowercase().contains(query) || b.to_lowercase().contains(query)
                });
                let mut n = 0;
                for (text, keys) in matching {
                    let text = label_left(text);
                    text.set_hexpand(true);
                    grid.attach(&text, 0, n, 1, 1);
                    let keys = Label::builder().label(if keys.is_empty() { "—" } else { keys }).xalign(1.0).build();
                    keys.add_css_class("dim-label");
                    grid.attach(&keys, 1, n, 1, 1);
                    n += 1;
                }
                if n > 0 {
                    list.append(&label_bold(group));
                    list.append(&grid);
                }
            }
        }
    ));
    fill("");
    search.connect_search_changed(move |s| fill(&s.text().to_lowercase()));
    win.present();
    search.grab_focus();
}

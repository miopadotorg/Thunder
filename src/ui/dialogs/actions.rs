// src/ui/dialogs/actions.rs — Adding, changing and importing custom actions
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    glib, Box as GtkBox, Button, CheckButton, Entry, Grid, Image, Label, ListBox, Orientation, ScrolledWindow, Window,
};

use super::{button_row, dialog_window, label_bold, label_dim, label_left, Style};
use crate::config::actions::{import_thunar_uca_xml, save_actions, CustomAction};
use crate::config::XdgPaths;
use crate::ui::context::{AppContext, AppEvent};
use crate::ui::keys::Accel;

/// File types offered as check boxes, with the prefixes they stand for.
const TYPES: [(&str, &str); 4] = [("Text", "text/"), ("Images", "image/"), ("Audio", "audio/"), ("Videos", "video/")];

pub fn open_custom_actions_dialog(ctx: &AppContext, parent: Option<&Window>) {
    let (win, root) = dialog_window(parent, "Custom Actions", 620);
    win.set_default_height(480);
    let hint = label_dim("Your own commands for the context menu.");
    root.append(&hint);
    let list = ListBox::new();
    list.add_css_class("boxed-list");
    // A click selects a row for the buttons below, and a double click edits it.
    list.set_activate_on_single_click(false);
    list.set_placeholder(Some(&Label::new(Some("No custom actions yet"))));
    root.append(&ScrolledWindow::builder().vexpand(true).child(&list).build());
    let status = label_dim("");
    status.set_wrap(true);
    root.append(&status);

    let bar = GtkBox::new(Orientation::Horizontal, 8);
    let icon_button = |icon: &str, tip: &str| {
        let b = Button::from_icon_name(icon);
        b.set_tooltip_text(Some(tip));
        bar.append(&b);
        b
    };
    let add = icon_button("list-add-symbolic", "Add an action");
    let edit = icon_button("document-edit-symbolic", "Edit");
    let remove = icon_button("list-remove-symbolic", "Remove");
    let up = icon_button("go-up-symbolic", "Move up");
    let down = icon_button("go-down-symbolic", "Move down");
    let space = GtkBox::builder().hexpand(true).build();
    bar.append(&space);
    let import = Button::with_label("Import from Thunar");
    let close = Button::with_label("Close");
    bar.append(&import);
    bar.append(&close);
    root.append(&bar);

    // Saves a changed list and shows it, with one row selected.
    let store = Rc::new(glib::clone!(
        #[strong]
        ctx,
        #[weak]
        status,
        #[weak]
        list,
        move |change: Box<dyn FnOnce(&mut Vec<CustomAction>)>, select: i32| {
            let mut actions = ctx.actions.borrow().clone();
            change(&mut actions);
            match save_actions(&ctx.xdg, &actions) {
                Ok(()) => {
                    ctx.actions.replace(actions);
                    ctx.events.emit(&AppEvent::Actions);
                    fill(&ctx, &list, select);
                }
                Err(e) => status.set_text(&format!("Could not save: {e}")),
            }
        }
    ));
    fill(ctx, &list, 0);

    let selected = glib::clone!(
        #[weak]
        list,
        #[upgrade_or_default]
        move || list.selected_row().map(|r| r.index() as usize)
    );
    let update_buttons = glib::clone!(
        #[weak]
        list,
        #[weak]
        edit,
        #[weak]
        remove,
        #[weak]
        up,
        #[weak]
        down,
        move || {
            let i = list.selected_row().map(|r| r.index());
            edit.set_sensitive(i.is_some());
            remove.set_sensitive(i.is_some());
            up.set_sensitive(i.is_some_and(|i| i > 0));
            down.set_sensitive(i.is_some_and(|i| list.row_at_index(i + 1).is_some()));
        }
    );
    update_buttons();
    list.connect_row_selected(move |_, _| update_buttons());

    add.connect_clicked(glib::clone!(
        #[strong]
        ctx,
        #[weak]
        win,
        #[strong]
        store,
        move |_| {
            let store = store.clone();
            let end = ctx.actions.borrow().len() as i32;
            let new = CustomAction {
                id: String::new(),
                name: String::new(),
                description: String::new(),
                command: String::new(),
                icon: "system-run".into(),
                patterns: vec!["*".into()],
                mime_prefixes: Vec::new(),
                for_directories: true,
                for_files: true,
                multiple_selection: true,
                shortcut: None,
            };
            open_editor(&ctx, &win, new, move |a| store(Box::new(move |list| list.push(a)), end));
        }
    ));
    let start_edit = Rc::new(glib::clone!(
        #[strong]
        ctx,
        #[weak]
        win,
        #[strong]
        store,
        #[strong]
        selected,
        move || {
            let Some(i) = selected() else { return };
            let Some(old) = ctx.actions.borrow().get(i).cloned() else { return };
            let store = store.clone();
            open_editor(&ctx, &win, old, move |a| {
                store(Box::new(move |list| if let Some(slot) = list.get_mut(i) { *slot = a }), i as i32)
            });
        }
    ));
    {
        let s = start_edit.clone();
        edit.connect_clicked(move |_| s());
    }
    list.connect_row_activated(move |_, _| start_edit());
    remove.connect_clicked(glib::clone!(
        #[strong]
        ctx,
        #[weak]
        win,
        #[strong]
        store,
        #[strong]
        selected,
        move |_| {
            let Some(i) = selected() else { return };
            let Some(name) = ctx.actions.borrow().get(i).map(|a| a.name.clone()) else { return };
            let store = store.clone();
            glib::spawn_future_local(async move {
                let title = format!("Remove the action “{name}”?");
                if super::confirm(Some(&win), &title, "", "Remove", Style::Destructive).await {
                    store(Box::new(move |list| if i < list.len() { list.remove(i); }), i.saturating_sub(1) as i32);
                }
            });
        }
    ));
    for (button, step) in [(&up, -1i32), (&down, 1)] {
        let (store, selected) = (store.clone(), selected.clone());
        button.connect_clicked(move |_| {
            let Some(i) = selected() else { return };
            let to = i as i32 + step;
            store(Box::new(move |list| if to >= 0 && (to as usize) < list.len() { list.swap(i, to as usize) }), to);
        });
    }
    import.connect_clicked(glib::clone!(
        #[strong]
        ctx,
        #[weak]
        status,
        #[strong]
        store,
        move |_| {
            let Some(file) = XdgPaths::thunar_uca_xml() else { return };
            let (ctx, store) = (ctx.clone(), store.clone());
            glib::spawn_future_local(async move {
                let shown = file.display().to_string();
                let read = ctx.blocking(move || std::fs::read_to_string(&file).map(|xml| import_thunar_uca_xml(&xml))).await;
                let text = match read {
                    Some(Ok(Ok(found))) => {
                        let known = ctx.actions.borrow().clone();
                        let total = found.len();
                        let is_new = |a: &CustomAction| !known.iter().any(|k| k.id == a.id || (k.name == a.name && k.command == a.command));
                        let new: Vec<_> = found.into_iter().filter(is_new).collect();
                        let n = new.len();
                        if n > 0 {
                            store(Box::new(move |list| list.extend(new)), known.len() as i32);
                        }
                        match (total, n) {
                            (0, _) => "Thunar has no custom actions".to_string(),
                            (_, 0) => "All of Thunar's actions are already here".into(),
                            (_, 1) => "Imported 1 action".into(),
                            (_, n) => format!("Imported {n} actions"),
                        }
                    }
                    Some(Ok(Err(e))) => format!("{shown} could not be understood: {e}"),
                    Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                        "Thunar has no custom actions on this computer".into()
                    }
                    Some(Err(e)) => format!("{shown} could not be read: {e}"),
                    None => return,
                };
                status.set_text(&text);
            });
        }
    ));
    close.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| win.close()
    ));
    win.present();
}

fn fill(ctx: &AppContext, list: &ListBox, select: i32) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
    for a in ctx.actions.borrow().iter() {
        let row = GtkBox::new(Orientation::Horizontal, 12);
        row.set_margin_top(6);
        row.set_margin_bottom(6);
        row.set_margin_start(8);
        row.set_margin_end(8);
        row.append(&Image::builder().icon_name(&a.icon).pixel_size(24).build());
        let text = GtkBox::new(Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.append(&label_bold(&a.name));
        let detail = label_dim(if a.description.is_empty() { &a.command } else { &a.description });
        detail.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        text.append(&detail);
        row.append(&text);
        if let Some(accel) = a.shortcut.as_deref().and_then(Accel::parse) {
            row.append(&label_dim(&accel.label()));
        }
        list.append(&row);
    }
    let last = ctx.actions.borrow().len() as i32 - 1;
    list.select_row(list.row_at_index(select.clamp(0, last.max(0))).as_ref());
}

/// A short name made of letters, digits and dashes that no other action has.
fn new_id(name: &str, taken: &[CustomAction]) -> String {
    let mut id: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    while id.contains("--") {
        id = id.replace("--", "-");
    }
    let id = match id.trim_matches('-') {
        "" => "action".to_string(),
        x => x.to_string(),
    };
    let free = |id: &str| !taken.iter().any(|a| a.id == id);
    if free(&id) {
        return id;
    }
    (2..).map(|n| format!("{id}-{n}")).find(|i| free(i)).unwrap_or(id)
}

fn split_list(text: &str) -> Vec<String> {
    text.split([';', ',']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

fn open_editor(ctx: &AppContext, parent: &Window, action: CustomAction, on_save: impl Fn(CustomAction) + 'static) {
    let is_new = action.id.is_empty();
    let (win, root) = dialog_window(Some(parent), if is_new { "New Action" } else { "Edit Action" }, 560);
    let grid = Grid::builder().row_spacing(8).column_spacing(12).build();
    let next = std::cell::Cell::new(0);
    let field = |name: &str, value: &str, hint: &str| {
        let e = Entry::builder().text(value).placeholder_text(hint).hexpand(true).build();
        let row = next.replace(next.get() + 1);
        grid.attach(&label_left(name), 0, row, 1, 1);
        grid.attach(&e, 1, row, 1, 1);
        e
    };
    let name = field("Name", &action.name, "Shown in the menu");
    let description = field("Description", &action.description, "");
    let command = field("Command", &action.command, "xdg-open %f");
    let row = next.replace(next.get() + 1);
    let codes = label_dim("%f one file   %F all files   %n name   %N all names   %d folder   %D all folders   %u address   %U all addresses");
    codes.set_wrap(true);
    codes.set_max_width_chars(52);
    grid.attach(&codes, 1, row, 1, 1);
    let icon = field("Icon", &action.icon, "Name of an icon");
    let shortcut = field("Shortcut", action.shortcut.as_deref().unwrap_or(""), "Ctrl+Alt+E");
    let patterns = field("File names", &action.patterns.join("; "), "*");
    patterns.set_tooltip_text(Some("Patterns separated by semicolons, such as *.jpg; *.png"));
    root.append(&grid);

    root.append(&label_bold("Show it for"));
    let kinds = GtkBox::new(Orientation::Horizontal, 14);
    let check = |label: &str, on: bool| {
        let c = CheckButton::with_label(label);
        c.set_active(on);
        kinds.append(&c);
        c
    };
    let folders = check("Folders", action.for_directories);
    let files = check("Files", action.for_files);
    let many = check("Several items at once", action.multiple_selection);
    root.append(&kinds);
    let types_row = GtkBox::new(Orientation::Horizontal, 14);
    types_row.append(&label_dim("Only these files:"));
    let types: Vec<(CheckButton, &'static str)> = TYPES
        .iter()
        .map(|(label, prefix)| {
            let c = CheckButton::with_label(label);
            c.set_active(action.mime_prefixes.iter().any(|m| m == prefix));
            types_row.append(&c);
            (c, *prefix)
        })
        .collect();
    let known = |m: &String| TYPES.iter().any(|(_, p)| p == m);
    let others = Entry::builder()
        .text(action.mime_prefixes.iter().filter(|m| !known(m)).cloned().collect::<Vec<_>>().join("; "))
        .placeholder_text("Other types")
        .tooltip_text("Types separated by semicolons, such as application/pdf. An exclamation mark excludes a type.")
        .hexpand(true)
        .build();
    types_row.append(&others);
    root.append(&types_row);
    types_row.set_sensitive(files.is_active());
    files.connect_toggled(glib::clone!(
        #[weak]
        types_row,
        move |f| types_row.set_sensitive(f.is_active())
    ));

    let status = label_dim("");
    status.set_wrap(true);
    root.append(&status);
    let row = button_row();
    let cancel = Button::with_label("Cancel");
    let save = Button::with_label("Save");
    Style::Suggested.apply(&save);
    row.append(&cancel);
    row.append(&save);
    root.append(&row);
    cancel.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| win.close()
    ));
    let ctx = ctx.clone();
    let first = name.clone();
    // Enter in a field saves, as in the other forms.
    for e in [&name, &description, &command, &icon, &shortcut, &patterns, &others] {
        e.connect_activate(glib::clone!(
            #[weak]
            save,
            move |_| save.emit_clicked()
        ));
    }
    save.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| {
            let text = |e: &Entry| e.text().trim().to_string();
            let mut new = action.clone();
            new.name = text(&name);
            new.command = text(&command);
            new.description = text(&description);
            new.icon = Some(text(&icon)).filter(|i| !i.is_empty()).unwrap_or_else(|| "system-run".into());
            new.patterns = split_list(&patterns.text());
            new.for_directories = folders.is_active();
            new.for_files = files.is_active();
            new.multiple_selection = many.is_active();
            new.mime_prefixes = types.iter().filter(|(c, _)| c.is_active()).map(|(_, p)| p.to_string()).collect();
            new.mime_prefixes.extend(split_list(&others.text()));
            new.shortcut = Some(text(&shortcut)).filter(|s| !s.is_empty());
            if new.name.is_empty() || new.command.is_empty() {
                return status.set_text("An action needs a name and a command");
            }
            if !new.for_directories && !new.for_files {
                return status.set_text("Choose files, folders or both");
            }
            if let Some(s) = &new.shortcut {
                let Some(accel) = Accel::parse(s) else {
                    return status.set_text(&format!("“{s}” is not a key combination. Example: Ctrl+Alt+E"));
                };
                if let Some(other) = ctx.keys.command(accel) {
                    return status.set_text(&format!("{} is already used for “{}”", accel.label(), command_label(other)));
                }
                let clash = |a: &&CustomAction| a.id != new.id && a.shortcut.as_deref().and_then(Accel::parse) == Some(accel);
                if let Some(a) = ctx.actions.borrow().iter().find(clash) {
                    return status.set_text(&format!("{} is already used for “{}”", accel.label(), a.name));
                }
            }
            if new.id.is_empty() {
                new.id = new_id(&new.name, &ctx.actions.borrow());
            }
            on_save(new);
            win.close();
        }
    ));
    win.present();
    first.grab_focus();
}

fn command_label(action: &str) -> &str {
    crate::ui::keys::COMMANDS.iter().find(|c| c.action == action).map_or(action, |c| c.label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_actions_get_their_own_id() {
        let mut a = crate::config::actions::default_actions()[0].clone();
        a.id = "to-pdf".into();
        assert_eq!(new_id("To PDF!", &[a]), "to-pdf-2");
        assert_eq!(new_id("日本", &[]), "action");
        assert_eq!(split_list("*.jpg; *.png,,"), ["*.jpg", "*.png"]);
    }
}

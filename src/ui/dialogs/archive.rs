// src/ui/dialogs/archive.rs — Name and format of a new archive
use gtk4::prelude::*;
use gtk4::{glib, Button, DropDown, Entry, Label, Window};

use super::{button_row, dialog_window, label_bold, Style};
use crate::fs::archive::CREATABLE;
use crate::fs::renamer::is_valid_name;

/// Asks what a new archive is called and gives its file name.
pub async fn ask_archive(parent: Option<&Window>, items: &str, name: &str, taken: impl Fn(&str) -> bool + 'static) -> Option<String> {
    let (win, root) = dialog_window(parent, "Create Archive", 460);
    win.set_resizable(false);
    root.append(&label_bold(&format!("Create an archive with {items}")));
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let entry = Entry::builder().text(name).hexpand(true).build();
    let labels: Vec<String> = CREATABLE.iter().map(|f| format!(".{f}")).collect();
    let format = DropDown::from_strings(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    row.append(&entry);
    row.append(&format);
    root.append(&row);
    let problem = Label::builder().xalign(0.0).wrap(true).css_classes(["dim-label"]).build();
    root.append(&problem);

    let buttons = button_row();
    let cancel = Button::with_label("Cancel");
    let ok = Button::with_label("Create");
    Style::Suggested.apply(&ok);
    buttons.append(&cancel);
    buttons.append(&ok);
    root.append(&buttons);

    let file_name = {
        let (entry, format) = (entry.downgrade(), format.downgrade());
        move || {
            let (entry, format) = (entry.upgrade()?, format.upgrade()?);
            Some(format!("{}.{}", entry.text(), CREATABLE.get(format.selected() as usize)?))
        }
    };
    let update = std::rc::Rc::new(glib::clone!(
        #[weak]
        entry,
        #[weak]
        ok,
        #[weak]
        problem,
        #[strong]
        file_name,
        move || {
            let name = file_name().unwrap_or_default();
            let why = match () {
                _ if entry.text().is_empty() => Some(""),
                _ if name.contains('/') || !is_valid_name(&name) => Some("This name cannot be used"),
                _ if taken(&name) => Some("There is already a file with this name"),
                _ => None,
            };
            ok.set_sensitive(why.is_none());
            problem.set_text(why.unwrap_or(""));
        }
    ));
    update();
    let u = update.clone();
    entry.connect_changed(move |_| u());
    format.connect_selected_notify(move |_| update());

    let (tx, rx) = async_channel::bounded(1);
    ok.connect_clicked(glib::clone!(
        #[weak]
        win,
        #[strong]
        tx,
        move |_| {
            if let Some(name) = file_name() {
                let _ = tx.try_send(name);
            }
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
    rx.recv().await.ok()
}

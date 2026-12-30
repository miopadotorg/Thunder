// src/ui/dialogs/properties.rs — What is known about files, and their permissions
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{
    glib, Align, Box as GtkBox, Button, CheckButton, DropDown, Grid, Image, Label, Orientation, Separator, StringList,
    Window,
};

use super::{button_row, dialog_window, label_bold, label_dim, label_left, Style};
use crate::fs::attrs::{change_mode, read_attributes, Attributes, ModeChange};
use crate::fs::mime::{sniff_file_mime, type_description};
use crate::fs::ops::count_items;
use crate::fs::renamer::read_media_metadata;
use crate::fs::scanner::query_disk_usage;
use crate::fs::{desktop, format_bytes, format_mode, format_timestamp, FileEntry, FileKind, UNKNOWN_TIME};
use crate::ui::context::{AppContext, AppEvent};
use crate::ui::thumbs::texture_from_rgba;

const WHO: [(&str, u32); 3] = [("Owner", 6), ("Group", 3), ("Others", 0)];
const BITS: [(&str, u32); 3] = [("Read", 4), ("Write", 2), ("Execute", 1)];

/// Rows of names and values.
struct Table {
    grid: Grid,
    next: Cell<i32>,
}

impl Table {
    fn add(&self, name: &str, value: &str) -> Label {
        let key = label_dim(name);
        key.set_xalign(1.0);
        key.set_valign(Align::Start);
        let label = Label::builder()
            .label(value)
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .natural_wrap_mode(gtk4::NaturalWrapMode::None)
            .max_width_chars(46)
            .hexpand(true)
            .selectable(true)
            .build();
        // Otherwise, the first of them would get the focus and show its text as selected.
        label.set_can_focus(false);
        let row = self.next.replace(self.next.get() + 1);
        self.grid.attach(&key, 0, row, 1, 1);
        self.grid.attach(&label, 1, row, 1, 1);
        label
    }

    fn add_widget(&self, name: &str, w: &impl IsA<gtk4::Widget>) {
        let key = label_dim(name);
        key.set_xalign(1.0);
        let row = self.next.replace(self.next.get() + 1);
        self.grid.attach(&key, 0, row, 1, 1);
        self.grid.attach(w, 1, row, 1, 1);
    }
}

/// Shows the properties of one or more items. Members of an archive are not on disk
/// (`on_disk` = false); only what the archive says about them is shown.
pub fn open_properties_dialog(ctx: &AppContext, parent: Option<&Window>, entries: Vec<FileEntry>, on_disk: bool) {
    let Some(first) = entries.first().cloned() else { return };
    let one = entries.len() == 1;
    let title = if one { first.name.clone() } else { count_items(entries.len()) };
    let (win, root) = dialog_window(parent, &format!("Properties of {title}"), 460);
    win.set_modal(false);
    let stop = Arc::new(AtomicBool::new(false));
    win.connect_destroy({
        let stop = stop.clone();
        move |_| stop.store(true, Ordering::Relaxed)
    });

    let head = GtkBox::new(Orientation::Horizontal, 14);
    let icon = Image::builder().pixel_size(64).build();
    if one && first.is_dir && on_disk {
        ctx.set_folder_icon(&icon, &first.path, 128);
    } else if one {
        icon.set_from_gicon(&ctx.icon_for(&first));
    } else {
        icon.set_icon_name(Some("edit-copy"));
    }
    let name = Label::builder().label(&title).xalign(0.0).wrap(true).max_width_chars(34).css_classes(["title-3"]).build();
    name.set_natural_wrap_mode(gtk4::NaturalWrapMode::None);
    name.set_hexpand(true);
    name.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    head.append(&icon);
    head.append(&name);
    root.append(&head);

    let table = Table { grid: Grid::builder().row_spacing(7).column_spacing(14).build(), next: Cell::new(0) };
    root.append(&table.grid);
    let same_type = entries.iter().all(|e| e.mime == first.mime && e.is_dir == first.is_dir);
    let text = if same_type { type_text(&first) } else { "Different types".into() };
    let kind = table.add("Type", &text);
    let same_folder = entries.iter().all(|e| e.path.parent() == first.path.parent());
    if on_disk {
        let folder = first.path.parent().map(|p| p.to_string_lossy().into_owned());
        let text = if same_folder { folder.unwrap_or_else(|| "—".into()) } else { "Different folders".into() };
        table.add("Location", &text);
    }
    if let Some(target) = first.symlink_target.as_ref().filter(|_| one) {
        let broken = if first.kind == FileKind::BrokenSymlink { " (does not exist)" } else { "" };
        table.add("Points to", &format!("{target}{broken}"));
    }
    let known = if first.is_dir || !one { "Counting…".to_string() } else { full_size(first.size_bytes) };
    let size = table.add("Size", &known);
    if !on_disk {
        let bytes = entries.iter().map(|e| e.size_bytes).sum();
        size.set_text(&if first.is_dir && one { "—".into() } else { full_size(bytes) });
    } else if first.is_dir || !one {
        count_contents(ctx, &size, entries.iter().map(|e| e.path.clone()).collect(), stop);
    }
    if one {
        let when = |t: i64| if t == UNKNOWN_TIME { "Unknown".to_string() } else { format_timestamp(t) };
        table.add("Modified", &when(first.modified_ts));
    }
    if !on_disk {
        if one && first.mode != 0 {
            table.add("Permissions", &format_mode(first.mode));
        }
        return finish(&win, &root, &button_row());
    }

    // Everything else has to be read from the disk first.
    let permissions = GtkBox::new(Orientation::Vertical, 10);
    root.append(&permissions);
    let (ctx, parent) = (ctx.clone(), win.downgrade());
    let buttons = button_row();
    let row = buttons.clone();
    glib::spawn_future_local(async move {
        let paths: Vec<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
        let read = ctx.blocking(move || paths.iter().map(|p| read_attributes(p)).collect::<Result<Vec<_>, _>>()).await;
        if parent.upgrade().is_none() {
            return;
        }
        match read {
            Some(Ok(attrs)) => {
                if one {
                    table.add("Opened", &format_timestamp(attrs[0].accessed));
                    if let Some(t) = attrs[0].created {
                        table.add("Created", &format_timestamp(t));
                    }
                }
                let common = |get: fn(&Attributes) -> &String| {
                    let first = get(&attrs[0]);
                    if attrs.iter().all(|a| get(a) == first) { first.clone() } else { "different".into() }
                };
                table.add("Owner", &format!("{}, group {}", common(|a| &a.owner), common(|a| &a.group)));
                if one && first.is_dir {
                    if let Ok(u) = query_disk_usage(first.path.clone()).await {
                        let text = format!("{} free of {}", format_bytes(u.available_bytes), format_bytes(u.total_bytes));
                        table.add("Volume", &text);
                    }
                }
                add_permissions(&ctx, &permissions, &row, &entries, &attrs);
            }
            Some(Err(e)) => permissions.append(&label_dim(&e.to_string())),
            None => {}
        }
        if one && !first.is_dir {
            add_file_details(&ctx, &table, &kind, &icon, &first).await;
        }
    });
    finish(&win, &root, &buttons);
}

fn finish(win: &Window, root: &GtkBox, row: &GtkBox) {
    let close = Button::with_label("Close");
    close.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| win.close()
    ));
    row.prepend(&close);
    root.append(row);
    win.present();
    close.grab_focus();
}

fn type_text(e: &FileEntry) -> String {
    let link = if matches!(e.kind, FileKind::Symlink | FileKind::BrokenSymlink) { "Link to " } else { "" };
    match e.kind {
        FileKind::BrokenSymlink => "Broken link".into(),
        _ if e.is_dir => format!("{link}{}", if link.is_empty() { "Folder" } else { "folder" }),
        _ => format!("{link}{} ({})", type_description(&e.mime), e.mime),
    }
}

fn full_size(bytes: u64) -> String {
    let digits = bytes.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push('\u{202f}');
        }
        grouped.push(c);
    }
    if bytes < 1024 { format!("{grouped} bytes") } else { format!("{} ({grouped} bytes)", format_bytes(bytes)) }
}

/// Adds up everything inside the items and shows the sum while it grows.
fn count_contents(ctx: &AppContext, label: &Label, paths: Vec<PathBuf>, stop: Arc<AtomicBool>) {
    let sums = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
    let task = {
        let sums = sums.clone();
        ctx.runtime.spawn_blocking(move || {
            for item in paths.iter().flat_map(|p| crate::fs::util::walk(p)).flatten() {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                if !item.file_type().is_dir() {
                    sums.0.fetch_add(1, Ordering::Relaxed);
                    sums.1.fetch_add(item.metadata().map_or(0, |m| m.len()), Ordering::Relaxed);
                }
            }
        })
    };
    let weak = label.downgrade();
    glib::spawn_future_local(async move {
        loop {
            let done = task.is_finished();
            let Some(label) = weak.upgrade() else { return };
            let (files, bytes) = (sums.0.load(Ordering::Relaxed), sums.1.load(Ordering::Relaxed));
            let files = if files == 1 { "1 file".to_string() } else { format!("{files} files") };
            label.set_text(&format!("{files}, {}{}", full_size(bytes), if done { "" } else { " …" }));
            if done {
                return;
            }
            drop(label);
            glib::timeout_future(Duration::from_millis(150)).await;
        }
    });
}

/// Type from the content, picture, media details and the program that opens it.
async fn add_file_details(ctx: &AppContext, table: &Table, kind: &Label, icon: &Image, e: &FileEntry) {
    let (path, name, file_kind) = (e.path.clone(), e.name.clone(), e.kind);
    let regular = matches!(e.kind, FileKind::Regular | FileKind::Symlink);
    let sniffed = ctx.runtime.spawn(async move { sniff_file_mime(&path, &name, file_kind, false).await }).await;
    let mut entry = e.clone();
    if let Ok(mime) = sniffed {
        entry.mime = mime;
        kind.set_text(&type_text(&entry));
    }
    if !regular {
        return;
    }
    if entry.supports_thumbnail() {
        let (thumbs, path) = (ctx.runtime.thumbs.clone(), entry.path.clone());
        if let Ok(Ok(t)) = ctx.runtime.spawn(async move { thumbs.request_sized(path, 128).await }).await {
            icon.set_paintable(Some(&texture_from_rgba(t.width, t.height, t.rgba.to_vec())));
        }
    }
    if entry.is_image() {
        let path = entry.path.clone();
        if let Some(m) = ctx.blocking(move || read_media_metadata(&path)).await {
            if let (Some(w), Some(h)) = (m.width, m.height) {
                table.add("Image size", &format!("{w} × {h} pixels"));
            }
            if let Some(d) = m.exif_date {
                table.add("Taken", &d);
            }
            if let Some(c) = m.exif_model {
                table.add("Camera", &c);
            }
        }
    }
    add_open_with(ctx, table, &entry);
}

fn add_open_with(ctx: &AppContext, table: &Table, entry: &FileEntry) {
    let mime = entry.mime.clone();
    let mut apps = desktop::list_desktop_apps_sync(Some(&mime));
    apps.retain(|a| a.recommended || a.is_default);
    if apps.is_empty() {
        return;
    }
    let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
    let choice = DropDown::new(Some(StringList::new(&names)), None::<gtk4::Expression>);
    let default = apps.iter().position(|a| a.is_default);
    choice.set_selected(default.map_or(gtk4::INVALID_LIST_POSITION, |i| i as u32));
    choice.set_tooltip_text(Some("Opens all files of this type"));
    let ctx = ctx.clone();
    choice.connect_selected_notify(move |c| {
        if let Some(app) = apps.get(c.selected() as usize) {
            if let Err(e) = desktop::set_default_app_for_mime(&app.desktop_id, &mime) {
                ctx.jobs.toast(&e.to_string());
            }
        }
    });
    table.add_widget("Opens with", &choice);
}

fn add_permissions(ctx: &AppContext, area: &GtkBox, buttons: &GtkBox, entries: &[FileEntry], attrs: &[Attributes]) {
    // Permissions of a link are those of its target, which may be anywhere.
    let editable: Vec<PathBuf> =
        entries.iter().zip(attrs).filter(|(e, _)| e.symlink_target.is_none()).map(|(e, _)| e.path.clone()).collect();
    if editable.is_empty() {
        return;
    }
    let modes: Vec<u32> = entries.iter().zip(attrs).filter(|(e, _)| e.symlink_target.is_none()).map(|(_, a)| a.mode).collect();
    let may_change = attrs.iter().all(|a| a.may_change || a.mode & libc::S_IFMT == libc::S_IFLNK);
    area.append(&Separator::new(Orientation::Horizontal));
    let title = GtkBox::new(Orientation::Horizontal, 10);
    title.append(&label_bold("Permissions"));
    let octal = label_dim("");
    octal.set_selectable(true);
    octal.set_can_focus(false);
    title.append(&octal);
    area.append(&title);

    let grid = Grid::builder().row_spacing(4).column_spacing(18).build();
    let mut checks: Vec<(u32, CheckButton)> = Vec::new();
    for (row, (who, shift)) in WHO.into_iter().enumerate() {
        grid.attach(&label_left(who), 0, row as i32, 1, 1);
        for (col, (what, bit)) in BITS.into_iter().enumerate() {
            let bit = bit << shift;
            let check = CheckButton::with_label(if bit & 0o111 != 0 && entries.iter().all(|e| e.is_dir) { "Enter" } else { what });
            let on = modes.iter().filter(|m| *m & bit != 0).count();
            check.set_active(on == modes.len());
            check.set_inconsistent(on > 0 && on < modes.len());
            check.set_sensitive(may_change);
            grid.attach(&check, col as i32 + 1, row as i32, 1, 1);
            checks.push((bit, check));
        }
    }
    area.append(&grid);
    if !may_change {
        area.append(&label_dim("Only the owner can change them."));
    }
    let recursive = CheckButton::with_label("Also change everything inside");
    recursive.set_visible(may_change && entries.iter().any(|e| e.is_dir));
    area.append(&recursive);
    let status = label_dim("");
    status.set_wrap(true);
    status.set_max_width_chars(50);
    status.set_visible(false);
    let apply = Button::with_label("Apply");
    Style::Suggested.apply(&apply);
    apply.set_sensitive(false);
    area.append(&status);
    apply.set_visible(may_change);
    buttons.append(&apply);

    let checks = Rc::new(checks);
    let read = {
        let checks = checks.clone();
        move || {
            let mut change = ModeChange { mask: 0, bits: 0 };
            for (bit, c) in checks.iter().filter(|(_, c)| !c.is_inconsistent()) {
                change.mask |= bit;
                change.bits |= if c.is_active() { *bit } else { 0 };
            }
            change
        }
    };
    let modes = Rc::new(RefCell::new(modes));
    let show_octal = {
        let (read, modes, octal) = (read.clone(), modes.clone(), octal.clone());
        move || {
            let c = read();
            let new = |m: u32| (m & 0o7777 & !c.mask) | c.bits;
            let first = new(modes.borrow()[0]);
            let same = modes.borrow().iter().all(|m| new(*m) == first);
            let kind = modes.borrow()[0] & libc::S_IFMT;
            octal.set_text(&if same { format!("{}  {first:04o}", format_mode(kind | first)) } else { "different".into() });
        }
    };
    show_octal();
    for (_, c) in checks.iter() {
        let (show, apply) = (show_octal.clone(), apply.clone());
        c.connect_toggled(move |c| {
            c.set_inconsistent(false);
            show();
            apply.set_sensitive(true);
        });
    }
    recursive.connect_toggled(glib::clone!(
        #[weak]
        apply,
        move |_| apply.set_sensitive(true)
    ));
    let ctx = ctx.clone();
    apply.connect_clicked(move |apply| {
        apply.set_sensitive(false);
        status.set_text("Changing…");
        status.set_visible(true);
        let (change, deep, paths) = (read(), recursive.is_active(), editable.clone());
        let (ctx, status, apply, modes) = (ctx.clone(), status.clone(), apply.clone(), modes.clone());
        glib::spawn_future_local(async move {
            let changed = paths.clone();
            let work = move || {
                let results: Vec<_> = changed.iter().map(|p| change_mode(p, change, deep)).collect();
                let failed: usize = results.iter().map(|r| r.0).sum();
                (failed, results.into_iter().find_map(|r| r.1))
            };
            let Some((failed, reason)) = ctx.blocking(work).await else { return };
            for p in &paths {
                if let Some(dir) = p.parent() {
                    ctx.events.emit(&AppEvent::DirDirty(dir.to_path_buf()));
                }
            }
            match reason {
                None => {
                    modes.borrow_mut().iter_mut().for_each(|m| *m = (*m & !change.mask) | change.bits);
                    status.set_text("Changed");
                }
                Some(e) if failed == 1 => status.set_text(&e.to_string()),
                Some(e) => status.set_text(&format!("{} could not be changed. {e}", count_items(failed))),
            }
            if failed > 0 {
                apply.set_sensitive(true);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::full_size;

    #[test]
    fn sizes_show_all_digits() {
        assert_eq!(full_size(5), "5 bytes");
        assert!(full_size(1_234_567).ends_with("(1\u{202f}234\u{202f}567 bytes)"));
    }
}

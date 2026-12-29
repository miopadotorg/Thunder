// src/ui/inspector.rs — The preview panel: a look at the selected file without opening it
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{
    glib, Align, Box as GtkBox, Button, ContentFit, Image, Label, Orientation, Picture, PolicyType, ScrolledWindow,
    TextView, Widget, WrapMode,
};

use crate::fs::archive::list_archive_dir;
use crate::fs::mime::{is_text_type, sniff_mime_sync, type_description};
use crate::fs::renamer::{read_media_metadata, MediaMetadata};
use crate::fs::scanner::query_disk_usage;
use crate::fs::{format_bytes, format_mode, format_timestamp, FileEntry, FileKind, UNKNOWN_TIME};
use crate::ui::context::AppContext;
use crate::ui::location::Location;
use crate::ui::thumbs::texture_from_rgba;

const TEXT_BYTES: usize = 8 * 1024;
const ARCHIVE_NAMES: usize = 40;

#[derive(Clone)]
pub struct Inspector(Rc<Inner>);

struct Inner {
    widget: GtkBox,
    ctx: AppContext,
    title: Label,
    subtitle: Label,
    preview: GtkBox,
    rows: GtkBox,
    buttons: GtkBox,
    wait: Cell<Option<glib::SourceId>>,
    /// Counts what was shown, so that late results for something else are dropped.
    turn: Arc<AtomicU64>,
}

impl Inspector {
    pub fn new(ctx: &AppContext) -> Self {
        let widget = GtkBox::new(Orientation::Vertical, 8);
        widget.add_css_class("thunder-inspector");
        widget.set_width_request(275);
        widget.set_hexpand(false);
        let head = Label::builder().label("PREVIEW").xalign(0.0).css_classes(["thunder-section-label"]).build();
        widget.append(&head);

        let label = |class: &str| {
            let l = Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk4::pango::WrapMode::WordChar).build();
            l.add_css_class(class);
            l
        };
        let (title, subtitle) = (label("heading"), label("dim-label"));
        title.set_selectable(true);
        let preview = GtkBox::new(Orientation::Vertical, 6);
        preview.add_css_class("thunder-inspector-preview");
        let rows = GtkBox::new(Orientation::Vertical, 4);
        let buttons = GtkBox::new(Orientation::Horizontal, 6);
        buttons.set_homogeneous(true);

        let inner = GtkBox::new(Orientation::Vertical, 10);
        inner.append(&preview);
        inner.append(&title);
        inner.append(&subtitle);
        inner.append(&rows);
        inner.append(&buttons);
        let scroll = ScrolledWindow::builder().vexpand(true).hscrollbar_policy(PolicyType::Never).child(&inner).build();
        widget.append(&scroll);
        Self(Rc::new(Inner {
            widget,
            ctx: ctx.clone(),
            title,
            subtitle,
            preview,
            rows,
            buttons,
            wait: Cell::new(None),
            turn: Arc::default(),
        }))
    }

    pub fn widget(&self) -> &GtkBox {
        &self.0.widget
    }

    /// Shows the selection, or the location itself when nothing is selected. Waits a moment, so
    /// that going through a list quickly does not load a preview for every file on the way.
    pub fn show(&self, entries: Vec<Rc<FileEntry>>, location: Location, items: u32) {
        let turn = self.0.turn.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(old) = self.0.wait.take() {
            old.remove();
        }
        if !self.0.widget.get_visible() {
            return;
        }
        let me = Rc::downgrade(&self.0);
        let id = glib::timeout_add_local_once(Duration::from_millis(70), move || {
            let Some(me) = me.upgrade() else { return };
            me.wait.set(None);
            glib::spawn_future_local(async move {
                match entries.as_slice() {
                    [] => me.show_location(location, items, turn).await,
                    [one] => me.show_entry(one, turn).await,
                    many => me.show_many(many),
                }
            });
        });
        self.0.wait.set(Some(id));
    }

    /// Stops loading. For when the panel is hidden.
    pub fn stop(&self) {
        self.0.turn.fetch_add(1, Ordering::Relaxed);
    }
}

impl Inner {
    fn current(&self, turn: u64) -> bool {
        self.turn.load(Ordering::Relaxed) == turn
    }

    fn start(&self, title: &str, subtitle: &str, icon: &Image) {
        for b in [&self.rows, &self.buttons] {
            clear(b);
        }
        self.title.set_text(title);
        self.subtitle.set_text(subtitle);
        icon.set_pixel_size(80);
        icon.set_halign(Align::Center);
        self.set_preview(icon);
    }

    fn set_preview(&self, w: &impl IsA<Widget>) {
        clear(&self.preview);
        self.preview.append(w);
    }

    fn row(&self, name: &str, value: &str) {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        let key = Label::builder().label(name).xalign(0.0).yalign(0.0).width_request(82).build();
        key.add_css_class("dim-label");
        let value = Label::builder().label(value).xalign(0.0).hexpand(true).wrap(true).selectable(true).build();
        value.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        row.append(&key);
        row.append(&value);
        self.rows.append(&row);
    }

    fn button(&self, label: &str, icon: &str, action: &str) {
        let b = Button::builder().icon_name(icon).tooltip_text(label).action_name(action).build();
        b.set_focus_on_click(false);
        self.buttons.append(&b);
    }

    async fn show_location(&self, location: Location, items: u32, turn: u64) {
        let icon = Image::new();
        match &location {
            Location::Trash => icon.set_icon_name(Some("user-trash-symbolic")),
            Location::Archive { .. } => icon.set_icon_name(Some("package-x-generic-symbolic")),
            Location::Dir(p) => self.ctx.set_folder_icon(&icon, p, 160),
        }
        self.start(&location.title(), &location.display(), &icon);
        self.row("Items", &items.to_string());
        self.button("Copy Path", "edit-copy-symbolic", "win.copy-path");
        let Location::Dir(dir) = location else { return };
        if let Ok(Ok(du)) = self.ctx.runtime.spawn(query_disk_usage(dir)).await {
            if self.current(turn) {
                self.row("Free", &format_bytes(du.available_bytes));
                self.row("Used", &format_bytes(du.total_bytes.saturating_sub(du.free_bytes)));
                self.row("Disk Size", &format_bytes(du.total_bytes));
            }
        }
    }

    fn show_many(&self, entries: &[Rc<FileEntry>]) {
        let dirs = entries.iter().filter(|e| e.is_dir).count();
        let parts: Vec<String> = [(dirs, "folder"), (entries.len() - dirs, "file")]
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}{}", if *n == 1 { "" } else { "s" }))
            .collect();
        let icon = Image::from_icon_name("edit-select-all-symbolic");
        self.start(&format!("{} items selected", entries.len()), &parts.join(", "), &icon);
        if dirs < entries.len() {
            // What is inside of folders is not known here. Properties adds it up.
            let total = entries.iter().filter(|e| !e.is_dir).map(|e| e.size_bytes).sum();
            self.row(if dirs > 0 { "Files Only" } else { "Total Size" }, &format_bytes(total));
        }
        if entries.iter().all(|e| e.kind != FileKind::ArchiveEntry) {
            self.button("Rename All", "document-edit-symbolic", "win.rename");
            self.button("Copy Paths", "edit-copy-symbolic", "win.copy-path");
            self.button("Move to Trash", "user-trash-symbolic", "win.trash");
        }
    }

    async fn show_entry(&self, e: &FileEntry, turn: u64) {
        let icon = Image::new();
        if e.is_dir && e.kind != FileKind::ArchiveEntry {
            self.ctx.set_folder_icon(&icon, &e.path, 160);
        } else {
            icon.set_from_gicon(&self.ctx.icon_for(e));
        }
        self.start(&e.name, &e.display_type(), &icon);
        if !e.is_dir {
            self.row("Size", &format_bytes(e.size_bytes));
        }
        if e.modified_ts != UNKNOWN_TIME {
            self.row("Modified", &format_timestamp(e.modified_ts));
        }
        if let Some(target) = &e.symlink_target {
            self.row("Link To", target);
        }
        self.button("Open", "document-open-symbolic", "win.open");
        if e.kind == FileKind::ArchiveEntry {
            return;
        }
        self.row("Permissions", &format!("{} ({:03o})", format_mode(e.mode), e.mode & 0o7777));
        if let Some(color) = self.ctx.folder_colors.explicit_swatch(&e.path).filter(|_| e.is_dir) {
            self.row("Color", color.label);
        }
        self.button("Rename", "document-edit-symbolic", "win.rename");
        self.button("Copy Path", "edit-copy-symbolic", "win.copy-path");
        self.button("Move to Trash", "user-trash-symbolic", "win.trash");
        let readable = matches!(e.kind, FileKind::Regular | FileKind::Symlink | FileKind::Directory);
        if !readable || self.ctx.runtime.mounts.is_remote_path(&e.path) {
            return;
        }
        if e.is_dir {
            self.show_folder(&e.path, turn).await;
        } else if e.is_archive() {
            self.show_archive(&e.path, turn).await;
        } else if e.supports_thumbnail() {
            self.show_picture(e, turn).await;
        } else {
            self.show_text(e, turn).await;
        }
    }

    async fn show_folder(&self, path: &Path, turn: u64) {
        let dir = path.to_path_buf();
        let names = self.ctx.blocking(move || {
            let mut names: Vec<(bool, String)> = std::fs::read_dir(dir)
                .ok()?
                .flatten()
                .map(|e| (!e.file_type().is_ok_and(|t| t.is_dir()), e.file_name().to_string_lossy().into_owned()))
                .collect();
            names.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| crate::fs::natural_cmp(&a.1, &b.1)));
            Some(names)
        });
        if let Some(Some(names)) = names.await {
            if self.current(turn) {
                self.row("Contains", &crate::fs::ops::count_items(names.len()));
            }
        }
    }

    async fn show_archive(&self, path: &Path, turn: u64) {
        let now = self.turn.clone();
        let listing = list_archive_dir(path.to_path_buf(), String::new(), move || now.load(Ordering::Relaxed) == turn);
        let Ok(Ok(items)) = self.ctx.runtime.spawn(listing).await else { return };
        if !self.current(turn) {
            return;
        }
        self.row("Contains", &format!("{} at the top level", crate::fs::ops::count_items(items.len())));
        let mut lines: Vec<String> =
            items.iter().take(ARCHIVE_NAMES).map(|i| format!("{}{}", i.name, if i.is_dir { "/" } else { "" })).collect();
        if items.len() > ARCHIVE_NAMES {
            lines.push("…".into());
        }
        if !lines.is_empty() {
            self.set_preview(&text_view(&lines.join("\n")));
        }
    }

    async fn show_picture(&self, e: &FileEntry, turn: u64) {
        let (thumbs, path) = (self.ctx.runtime.thumbs.clone(), e.path.clone());
        let image = self.ctx.runtime.spawn(async move { thumbs.request_sized(path, 512).await }).await;
        if !self.current(turn) {
            return;
        }
        if let Ok(Ok(t)) = image {
            let picture = Picture::for_paintable(&texture_from_rgba(t.width, t.height, t.rgba));
            picture.set_content_fit(ContentFit::ScaleDown);
            picture.set_height_request(200);
            self.set_preview(&picture);
        }
        if e.is_image() {
            let path = e.path.clone();
            let info: MediaMetadata = self.ctx.blocking(move || read_media_metadata(&path)).await.unwrap_or_default();
            if !self.current(turn) {
                return;
            }
            if let (Some(w), Some(h)) = (info.width, info.height) {
                self.row("Dimensions", &format!("{w} × {h}"));
            }
            if let Some(date) = &info.exif_date {
                self.row("Taken", date);
            }
            let camera: Vec<&str> = [&info.exif_make, &info.exif_model].into_iter().flatten().map(String::as_str).collect();
            if !camera.is_empty() {
                self.row("Camera", &camera.join(" "));
            }
        }
    }

    async fn show_text(&self, e: &FileEntry, turn: u64) {
        let (path, name, mime) = (e.path.clone(), e.name.clone(), e.mime.clone());
        let found = self.ctx.blocking(move || {
            let mime = sniff_mime_sync(&path, &name).unwrap_or(mime);
            let text = if is_text_type(&mime) { read_start(&path) } else { None };
            (mime, text)
        });
        let Some((mime, text)) = found.await else { return };
        if !self.current(turn) {
            return;
        }
        if e.kind == FileKind::Regular {
            self.subtitle.set_text(&type_description(&mime));
        }
        if let Some(text) = text {
            self.set_preview(&text_view(&text));
        }
    }
}

/// The first part of a text file. Never waits on pipes and devices.
fn read_start(path: &PathBuf) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(TEXT_BYTES as u64).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || buf.contains(&0) {
        return None;
    }
    // The end may fall inside of a character.
    let len = match std::str::from_utf8(&buf) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => buf.len(),
    };
    Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

fn text_view(text: &str) -> ScrolledWindow {
    let view = TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(WrapMode::WordChar).build();
    view.add_css_class("thunder-inspector-text");
    view.buffer().set_text(text);
    ScrolledWindow::builder().height_request(220).child(&view).build()
}

fn clear(b: &GtkBox) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_only_the_start_of_real_text_files() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        std::fs::write(&file, "é".repeat(TEXT_BYTES) + "x").unwrap();
        assert_eq!(read_start(&file).unwrap(), "é".repeat(TEXT_BYTES / 2));
        std::fs::write(&file, format!("x{}", "é".repeat(TEXT_BYTES))).unwrap();
        assert_eq!(read_start(&file).unwrap(), format!("x{}", "é".repeat(TEXT_BYTES / 2 - 1)));
        std::fs::write(&file, b"a\0b").unwrap();
        assert!(read_start(&file).is_none());
        let pipe = tmp.path().join("pipe");
        let c = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_start(&pipe).is_none());
    }
}

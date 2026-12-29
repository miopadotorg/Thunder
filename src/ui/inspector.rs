// src/ui/inspector.rs — Collapsible Quick-Look Preview Inspector (Space / toolbar toggle)
// Performs all image decoding, text snippet reads, archive listing, and folder counting off-thread.
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::cell::RefCell;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, Picture, ScrolledWindow, TextView,
    WrapMode,
};
use image::imageops::FilterType;
use image::ImageReader;

use crate::config::folder_colors::FolderColorStore;
use crate::fs::archive::list_archive_dir;
use crate::fs::renamer::read_media_metadata;
use crate::fs::{format_bytes, format_timestamp, format_mode, DiskUsage, FileEntry, FileKind};
use crate::runtime::RuntimeHub;
use crate::ui::FolderIconCache;

const PREVIEW_MAX_TEXT_BYTES: usize = 4096;
const PREVIEW_MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const PREVIEW_MAX_IMAGE_DIM: u32 = 8192;

#[derive(Debug, Clone)]
pub enum InspectorAction {
    Open(FileEntry),
    Rename(FileEntry),
    Trash(Vec<PathBuf>),
    CopyPath(PathBuf),
}

#[derive(Clone)]
pub struct PreviewInspector {
    pub widget: GtkBox,
    title_lbl: Label,
    subtitle_lbl: Label,
    preview_box: GtkBox,
    meta_box: GtkBox,
    actions_box: GtkBox,
    cancel: Rc<RefCell<Option<Arc<AtomicBool>>>>,
    runtime: RuntimeHub,
    folder_colors: FolderColorStore,
    default_folder_color: Rc<RefCell<String>>,
    icon_cache: FolderIconCache,
    on_action: Rc<dyn Fn(InspectorAction)>,
}

impl PreviewInspector {
    pub fn new(
        visible: bool,
        runtime: RuntimeHub,
        folder_colors: FolderColorStore,
        default_folder_color: Rc<RefCell<String>>,
        icon_cache: FolderIconCache,
        on_action: impl Fn(InspectorAction) + 'static,
    ) -> Self {
        let on_action: Rc<dyn Fn(InspectorAction)> = Rc::new(on_action);
        let root = GtkBox::new(Orientation::Vertical, 10);
        root.add_css_class("thunder-inspector");
        root.set_width_request(275);
        root.set_hexpand(false);
        root.set_visible(visible);

        let header = GtkBox::new(Orientation::Horizontal, 6);
        let hdr_lbl = Label::new(Some("INSPECTOR"));
        hdr_lbl.add_css_class("thunder-section-label");
        hdr_lbl.set_hexpand(true);
        hdr_lbl.set_xalign(0.0);
        hdr_lbl.set_margin_top(0);
        header.append(&hdr_lbl);
        root.append(&header);

        let scroll = ScrolledWindow::new();
        scroll.set_vexpand(true);
        scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);

        let inner = GtkBox::new(Orientation::Vertical, 10);
        let preview_box = GtkBox::new(Orientation::Vertical, 6);
        preview_box.set_halign(Align::Fill);

        let title_lbl = Label::new(Some("No Selection"));
        title_lbl.set_xalign(0.0);
        title_lbl.set_wrap(true);
        title_lbl.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        title_lbl.add_css_class("heading");

        let subtitle_lbl = Label::new(None);
        subtitle_lbl.set_xalign(0.0);
        subtitle_lbl.set_wrap(true);
        subtitle_lbl.add_css_class("dim-label");

        let meta_box = GtkBox::new(Orientation::Vertical, 4);
        let actions_box = GtkBox::new(Orientation::Horizontal, 6);
        actions_box.set_margin_top(4);

        inner.append(&preview_box);
        inner.append(&title_lbl);
        inner.append(&subtitle_lbl);
        inner.append(&gtk4::Separator::new(Orientation::Horizontal));
        inner.append(&meta_box);
        inner.append(&actions_box);
        scroll.set_child(Some(&inner));
        root.append(&scroll);

        Self {
            widget: root,
            title_lbl,
            subtitle_lbl,
            preview_box,
            meta_box,
            actions_box,
            cancel: Rc::new(RefCell::new(None)),
            runtime,
            folder_colors,
            default_folder_color,
            icon_cache,
            on_action,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.widget.is_visible()
    }

    pub fn set_visible(&self, visible: bool) {
        self.widget.set_visible(visible);
    }

    fn reset_cancel(&self) -> Arc<AtomicBool> {
        if let Some(old) = self.cancel.borrow_mut().take() {
            old.store(true, Ordering::Relaxed);
        }
        let next = Arc::new(AtomicBool::new(false));
        *self.cancel.borrow_mut() = Some(next.clone());
        next
    }

    pub fn inspect_dir(&self, dir: &Path, item_count: u32, disk: Option<DiskUsage>) {
        let _ = self.reset_cancel();
        clear_box(&self.preview_box);
        clear_box(&self.meta_box);
        clear_box(&self.actions_box);

        let icon = Image::new();
        icon.set_pixel_size(72);
        icon.set_halign(Align::Center);
        let def_col = self.default_folder_color.borrow().clone();
        if let Some(sw) = self.folder_colors.effective_swatch(dir, &def_col) {
            let tex = self.icon_cache.get_or_render(sw, 96);
            icon.set_paintable(Some(&tex));
        } else {
            icon.set_icon_name(Some("folder-symbolic"));
        }
        let frame = GtkBox::new(Orientation::Vertical, 0);
        frame.add_css_class("thunder-inspector-preview");
        frame.set_margin_top(4);
        frame.set_margin_bottom(4);
        frame.append(&icon);
        self.preview_box.append(&frame);

        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
        self.title_lbl.set_text(&name);
        self.subtitle_lbl.set_text(&dir.display().to_string());

        add_meta_row(&self.meta_box, "Items", &format!("{item_count}"));
        if let Some(du) = disk {
            let used = du.total_bytes.saturating_sub(du.available_bytes);
            add_meta_row(&self.meta_box, "Free Space", &format_bytes(du.available_bytes));
            add_meta_row(&self.meta_box, "Total Disk", &format_bytes(du.total_bytes));
            add_meta_row(&self.meta_box, "Used", &format_bytes(used));
        }

        let copy_btn = action_btn("Copy Path", "edit-copy-symbolic");
        let cb = self.on_action.clone();
        let p = dir.to_path_buf();
        copy_btn.connect_clicked(move |_| cb(InspectorAction::CopyPath(p.clone())));
        self.actions_box.append(&copy_btn);
    }

    pub fn inspect_selection(
        &self,
        entries: &[FileEntry],
        current_dir: &Path,
        item_count: u32,
        disk: Option<DiskUsage>,
    ) {
        if entries.is_empty() {
            self.inspect_dir(current_dir, item_count, disk);
            return;
        }
        if entries.len() > 1 {
            let _ = self.reset_cancel();
            clear_box(&self.preview_box);
            clear_box(&self.meta_box);
            clear_box(&self.actions_box);

            let icon = Image::from_icon_name("edit-select-all-symbolic");
            icon.set_pixel_size(56);
            icon.set_halign(Align::Center);
            let frame = GtkBox::new(Orientation::Vertical, 0);
            frame.add_css_class("thunder-inspector-preview");
            frame.append(&icon);
            self.preview_box.append(&frame);

            let total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();
            let dirs = entries.iter().filter(|e| e.is_dir).count();
            let files = entries.len() - dirs;

            self.title_lbl.set_text(&format!("{} items selected", entries.len()));
            self.subtitle_lbl.set_text(&format!("{dirs} folder(s), {files} file(s)"));
            add_meta_row(&self.meta_box, "Total Size", &format_bytes(total_bytes));

            let trash_btn = action_btn("Trash", "user-trash-symbolic");
            let paths: Vec<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
            let cb = self.on_action.clone();
            trash_btn.connect_clicked(move |_| cb(InspectorAction::Trash(paths.clone())));
            self.actions_box.append(&trash_btn);
            return;
        }

        let entry = entries[0].clone();
        let cancel = self.reset_cancel();
        clear_box(&self.preview_box);
        clear_box(&self.meta_box);
        clear_box(&self.actions_box);

        let fallback_icon = Image::new();
        fallback_icon.set_pixel_size(72);
        fallback_icon.set_halign(Align::Center);
        let def_col = self.default_folder_color.borrow().clone();
        let folder_swatch = if entry.is_dir {
            self.folder_colors.effective_swatch(&entry.path, &def_col)
        } else {
            None
        };
        if let Some(sw) = folder_swatch {
            let tex = self.icon_cache.get_or_render(sw, 96);
            fallback_icon.set_paintable(Some(&tex));
        } else {
            fallback_icon.set_icon_name(Some(&entry.icon_name));
        }
        let frame = GtkBox::new(Orientation::Vertical, 4);
        frame.add_css_class("thunder-inspector-preview");
        frame.append(&fallback_icon);
        self.preview_box.append(&frame);

        self.title_lbl.set_text(&entry.name);
        self.subtitle_lbl.set_text(&entry.display_type());

        let size_str = if entry.is_dir {
            "—".to_string()
        } else {
            format_bytes(entry.size_bytes)
        };
        add_meta_row(&self.meta_box, "Size", &size_str);
        add_meta_row(&self.meta_box, "Modified", &format_timestamp(entry.modified_ts));
        add_meta_row(
            &self.meta_box,
            "Permissions",
            &format!("{} ({:04o})", format_mode(entry.mode), entry.mode & 0o7777),
        );
        if let Some(sw) = self.folder_colors.explicit_swatch(&entry.path) {
            add_meta_row(&self.meta_box, "Color Tag", sw.label);
        }
        if let Some(target) = &entry.symlink_target {
            add_meta_row(&self.meta_box, "Target", target);
        }

        // Quick action buttons
        let open_btn = action_btn("Open", "document-open-symbolic");
        {
            let cb = self.on_action.clone();
            let e = entry.clone();
            open_btn.connect_clicked(move |_| cb(InspectorAction::Open(e.clone())));
        }
        let ren_btn = action_btn("Rename", "document-edit-symbolic");
        {
            let cb = self.on_action.clone();
            let e = entry.clone();
            ren_btn.connect_clicked(move |_| cb(InspectorAction::Rename(e.clone())));
        }
        let copy_btn = action_btn("Path", "edit-copy-symbolic");
        {
            let cb = self.on_action.clone();
            let p = entry.path.clone();
            copy_btn.connect_clicked(move |_| cb(InspectorAction::CopyPath(p.clone())));
        }
        self.actions_box.append(&open_btn);
        self.actions_box.append(&ren_btn);
        self.actions_box.append(&copy_btn);

        // Skip heavy previews on remote mounts or broken symlinks
        if entry.kind == FileKind::BrokenSymlink || self.runtime.mounts.is_remote_path(&entry.path) {
            return;
        }

        let (tx, rx) = async_channel::bounded::<PreviewPayload>(1);
        let p = entry.path.clone();
        let is_image = entry.is_image();
        let is_archive = entry.is_archive();
        let is_dir = entry.is_dir;
        let is_text_hint = entry.mime.starts_with("text/")
            || matches!(
                entry.mime.as_str(),
                "application/json" | "application/toml" | "application/xml" | "application/javascript"
            );

        let rt = self.runtime.clone();
        rt.spawn(async move {
            let payload = if is_image {
                load_image_preview(p).await
            } else if is_archive {
                match list_archive_dir(p, String::new(), || true).await {
                    Ok(items) => {
                        let names: Vec<String> = items.iter().take(12).map(|i| i.name.clone()).collect();
                        Some(PreviewPayload::Lines {
                            label: format!("Archive ({} top items)", items.len()),
                            lines: names,
                        })
                    }
                    Err(_) => None,
                }
            } else if is_dir {
                let count = tokio::task::spawn_blocking(move || {
                    std::fs::read_dir(p)
                        .map(|rd| rd.take(10_000).count())
                        .unwrap_or(0)
                })
                .await
                .unwrap_or(0);
                Some(PreviewPayload::DirCount(count))
            } else if is_text_hint || entry.size_bytes <= 64 * 1024 {
                load_text_preview(p).await
            } else {
                None
            };
            if let Some(pl) = payload {
                let _ = tx.send(pl).await;
            }
        });

        let preview_box = self.preview_box.clone();
        let meta_box = self.meta_box.clone();
        glib::spawn_future_local(async move {
            if let Ok(payload) = rx.recv().await {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                match payload {
                    PreviewPayload::Image {
                        width,
                        height,
                        rgba,
                        orig_dims,
                        exif_date,
                        exif_model,
                    } => {
                        clear_box(&preview_box);
                        let bytes = glib::Bytes::from_owned(rgba);
                        let tex = gdk::MemoryTexture::new(
                            width as i32,
                            height as i32,
                            gdk::MemoryFormat::R8g8b8a8,
                            &bytes,
                            (width * 4) as usize,
                        );
                        let pic = Picture::for_paintable(&tex);
                        pic.set_can_shrink(true);
                        pic.set_height_request(175);
                        pic.set_content_fit(gtk4::ContentFit::Contain);
                        let card = GtkBox::new(Orientation::Vertical, 0);
                        card.add_css_class("thunder-inspector-preview");
                        card.append(&pic);
                        preview_box.append(&card);

                        if let Some((ow, oh)) = orig_dims {
                            add_meta_row(&meta_box, "Dimensions", &format!("{ow} × {oh}"));
                        }
                        if let Some(d) = exif_date {
                            add_meta_row(&meta_box, "Captured", &d);
                        }
                        if let Some(m) = exif_model {
                            add_meta_row(&meta_box, "Camera", &m);
                        }
                    }
                    PreviewPayload::Text(snippet) => {
                        clear_box(&preview_box);
                        let tv = TextView::new();
                        tv.set_editable(false);
                        tv.set_cursor_visible(false);
                        tv.set_monospace(true);
                        tv.set_wrap_mode(WrapMode::WordChar);
                        tv.add_css_class("thunder-inspector-text");
                        tv.buffer().set_text(&snippet);
                        let sc = ScrolledWindow::new();
                        sc.set_height_request(175);
                        sc.set_child(Some(&tv));
                        preview_box.append(&sc);
                    }
                    PreviewPayload::Lines { label, lines } => {
                        add_meta_row(&meta_box, "Contents", &label);
                        if !lines.is_empty() {
                            clear_box(&preview_box);
                            let tv = TextView::new();
                            tv.set_editable(false);
                            tv.set_cursor_visible(false);
                            tv.set_monospace(true);
                            tv.add_css_class("thunder-inspector-text");
                            tv.buffer().set_text(&lines.join("\n"));
                            let sc = ScrolledWindow::new();
                            sc.set_height_request(140);
                            sc.set_child(Some(&tv));
                            preview_box.append(&sc);
                        }
                    }
                    PreviewPayload::DirCount(n) => {
                        add_meta_row(&meta_box, "Children", &format!("{n} item(s)"));
                    }
                }
            }
        });
    }
}

enum PreviewPayload {
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        orig_dims: Option<(u32, u32)>,
        exif_date: Option<String>,
        exif_model: Option<String>,
    },
    Text(String),
    Lines {
        label: String,
        lines: Vec<String>,
    },
    DirCount(usize),
}

async fn load_image_preview(path: PathBuf) -> Option<PreviewPayload> {
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > PREVIEW_MAX_IMAGE_BYTES {
            return None;
        }
        let dims = ImageReader::open(&path)
            .ok()?
            .with_guessed_format()
            .ok()?
            .into_dimensions()
            .ok()?;
        if dims.0 == 0 || dims.1 == 0 || dims.0 > PREVIEW_MAX_IMAGE_DIM || dims.1 > PREVIEW_MAX_IMAGE_DIM {
            return None;
        }
        let img = ImageReader::open(&path)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?;
        let scaled = img.resize(260, 220, FilterType::Triangle).to_rgba8();
        let media = read_media_metadata(&path);
        Some(PreviewPayload::Image {
            width: scaled.width(),
            height: scaled.height(),
            rgba: scaled.into_raw(),
            orig_dims: Some(dims),
            exif_date: media.exif_date,
            exif_model: media.exif_model,
        })
    })
    .await
    .ok()
    .flatten()
}

async fn load_text_preview(path: PathBuf) -> Option<PreviewPayload> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut f = std::fs::File::open(&path).ok()?;
        let mut buf = vec![0u8; PREVIEW_MAX_TEXT_BYTES];
        let n = f.read(&mut buf).ok()?;
        if n == 0 || buf[..n].contains(&0) {
            return None;
        }
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        Some(PreviewPayload::Text(text))
    })
    .await
    .ok()
    .flatten()
}

fn add_meta_row(container: &GtkBox, key: &str, value: &str) {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    let kl = Label::new(Some(key));
    kl.set_xalign(0.0);
    kl.add_css_class("dim-label");
    kl.set_width_request(82);
    let vl = Label::new(Some(value));
    vl.set_xalign(0.0);
    vl.set_hexpand(true);
    vl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    vl.set_selectable(true);
    row.append(&kl);
    row.append(&vl);
    container.append(&row);
}

fn action_btn(label: &str, icon: &str) -> Button {
    let btn = Button::new();
    let row = GtkBox::new(Orientation::Horizontal, 4);
    let img = Image::from_icon_name(icon);
    let lbl = Label::new(Some(label));
    row.append(&img);
    row.append(&lbl);
    btn.set_child(Some(&row));
    btn.set_hexpand(true);
    btn
}

fn clear_box(b: &GtkBox) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

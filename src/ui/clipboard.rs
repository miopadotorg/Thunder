// src/ui/clipboard.rs — Copying and pasting files, compatible with other file managers
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};

use crate::ui::context::{AppContext, AppEvent};

/// Format of GNOME, Xfce, MATE and Cinnamon: "copy" or "cut", then one URI per line.
const GNOME_FILES: &str = "x-special/gnome-copied-files";
/// KDE marks a cut by adding "1" in this format to a plain URI list.
const KDE_CUT: &str = "application/x-kde-cutselection";
const URI_LIST: &str = "text/uri-list";

#[derive(Default)]
pub struct FileClipboard {
    /// Files that will be moved by the next paste; shown faded.
    cut: RefCell<HashSet<PathBuf>>,
    connected: Cell<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFiles {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
}

impl FileClipboard {
    pub fn is_cut(&self, path: &Path) -> bool {
        let cut = self.cut.borrow();
        !cut.is_empty() && cut.contains(path)
    }
}

pub fn file_list(paths: &[PathBuf]) -> gdk::FileList {
    let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
    gdk::FileList::from_array(&files)
}

/// Offers `paths` to other programs, also as text.
pub fn files_provider(paths: &[PathBuf]) -> gdk::ContentProvider {
    gdk::ContentProvider::for_value(&file_list(paths).to_value())
}

fn clipboard() -> Option<gdk::Clipboard> {
    gdk::Display::default().map(|d| d.clipboard())
}

pub fn copy_text(text: &str) {
    if let Some(c) = clipboard() {
        c.set_text(text);
    }
}

/// Whether the clipboard holds something that can be pasted into a folder.
pub fn has_pasteable() -> bool {
    clipboard().is_some_and(|c| {
        let f = c.formats();
        [GNOME_FILES, URI_LIST, "image/png"].iter().any(|m| f.contain_mime_type(m))
            || f.contains_type(gdk::FileList::static_type())
            || f.contains_type(gdk::Texture::static_type())
    })
}

/// Reads both formats: with or without the first "copy"/"cut" line.
pub fn parse_file_list(text: &str) -> ClipboardFiles {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).peekable();
    let cut = lines.peek() == Some(&"cut");
    let paths = lines
        .filter(|l| !matches!(*l, "cut" | "copy"))
        .filter_map(|l| if l.starts_with('/') { Some(l.into()) } else { gio::File::for_uri(l).path() })
        .collect();
    ClipboardFiles { paths, cut }
}

async fn read_bytes(clip: &gdk::Clipboard, mime: &str) -> Option<Vec<u8>> {
    let (stream, _) = clip.read_future(&[mime], glib::Priority::DEFAULT).await.ok()?;
    let mut data = Vec::new();
    loop {
        let chunk = stream.read_bytes_future(1 << 16, glib::Priority::DEFAULT).await.ok()?;
        if chunk.is_empty() {
            return Some(data);
        }
        data.extend_from_slice(&chunk);
        if data.len() > 64 << 20 {
            return None;
        }
    }
}

pub async fn read_files() -> Option<ClipboardFiles> {
    let clip = clipboard()?;
    let formats = clip.formats();
    if formats.contain_mime_type(GNOME_FILES) {
        let files = parse_file_list(&String::from_utf8_lossy(&read_bytes(&clip, GNOME_FILES).await?));
        if !files.paths.is_empty() {
            return Some(files);
        }
    }
    if !formats.contain_mime_type(URI_LIST) {
        return None;
    }
    let mut files = parse_file_list(&String::from_utf8_lossy(&read_bytes(&clip, URI_LIST).await?));
    if formats.contain_mime_type(KDE_CUT) {
        files.cut = read_bytes(&clip, KDE_CUT).await.is_some_and(|b| b.first() == Some(&b'1'));
    }
    (!files.paths.is_empty()).then_some(files)
}

/// An image on the clipboard, such as a screenshot, as a PNG file's content.
pub async fn read_image() -> Option<glib::Bytes> {
    let clip = clipboard()?;
    let formats = clip.formats();
    if !formats.contain_mime_type("image/png") && !formats.contains_type(gdk::Texture::static_type()) {
        return None;
    }
    Some(clip.read_texture_future().await.ok()??.save_to_png_bytes())
}

pub async fn read_text() -> Option<String> {
    let text = clipboard()?.read_text_future().await.ok()??;
    (!text.is_empty()).then(|| text.to_string())
}

impl AppContext {
    pub fn set_clipboard_files(&self, paths: Vec<PathBuf>, cut: bool) {
        let Some(clip) = clipboard() else { return };
        let mut text = String::from(if cut { "cut" } else { "copy" });
        for p in &paths {
            text.push('\n');
            text.push_str(&gio::File::for_path(p).uri());
        }
        let provider = gdk::ContentProvider::new_union(&[
            gdk::ContentProvider::for_bytes(GNOME_FILES, &glib::Bytes::from_owned(text.into_bytes())),
            gdk::ContentProvider::for_bytes(KDE_CUT, &glib::Bytes::from_static(if cut { b"1" } else { b"0" })),
            files_provider(&paths),
        ]);
        if let Err(e) = clip.set_content(Some(&provider)) {
            return self.jobs.toast(&format!("Could not copy: {}", e.message));
        }
        self.set_cut(if cut { paths.into_iter().collect() } else { HashSet::new() });

        // Once another program puts something on the clipboard, nothing is cut any more.
        if !self.clipboard.connected.replace(true) {
            let ctx = self.clone();
            clip.connect_changed(move |c| {
                if !c.is_local() {
                    ctx.set_cut(HashSet::new());
                }
            });
        }
    }

    fn set_cut(&self, paths: HashSet<PathBuf>) {
        if self.clipboard.cut.replace(paths.clone()) != paths {
            self.events.emit(&AppEvent::CutFiles);
        }
    }

    /// Call after cut files have been moved: their old paths no longer exist.
    pub fn cut_files_moved(&self, paths: &[PathBuf]) {
        let ours = !self.clipboard.cut.borrow().is_empty() && paths.iter().all(|p| self.clipboard.is_cut(p));
        if ours {
            if let Some(c) = clipboard() {
                let _ = c.set_content(None::<&gdk::ContentProvider>);
            }
        }
        self.set_cut(HashSet::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lists_of_other_file_managers_are_understood() {
        let gnome = parse_file_list("cut\nfile:///tmp/a%20b\nfile:///tmp/%C3%A9");
        assert_eq!(gnome, ClipboardFiles { paths: vec!["/tmp/a b".into(), "/tmp/é".into()], cut: true });
        let copy = parse_file_list("copy\nfile:///tmp/x");
        assert!(!copy.cut && copy.paths.len() == 1);
        let plain = parse_file_list("# comment\r\nfile:///tmp/x\r\nfile:///tmp/y\r\n");
        assert_eq!(plain.paths, [PathBuf::from("/tmp/x"), "/tmp/y".into()]);
        assert!(parse_file_list("https://example.com/").paths.is_empty());
    }
}

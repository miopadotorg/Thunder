// src/fs/mime.rs — MIME types from the shared MIME database, type descriptions and icon names
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use gtk4::gio;
use parking_lot::RwLock;

use crate::fs::FileKind;

pub const FOLDER_MIME: &str = "inode/directory";
pub const UNKNOWN_MIME: &str = "application/octet-stream";

/// Types for extensions the shared MIME database does not know or finds ambiguous.
fn builtin_type(name: &str) -> Option<&'static str> {
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "ts" | "tsx" | "mts" | "cts" => "text/typescript",
        "py" | "pyi" => "text/x-python",
        "iso" => "application/x-cd-image",
        "md" => "text/markdown",
        "zst" => "application/zstd",
        "conf" | "cfg" | "lock" | "env" => "text/plain",
        _ => return None,
    })
}

/// Guesses the MIME type from the name alone. Does no I/O and takes well under a microsecond, so
/// it is safe for listings with hundreds of thousands of entries.
pub fn guess_mime(name: &str, kind: FileKind, is_dir: bool) -> String {
    if is_dir {
        return FOLDER_MIME.into();
    }
    if kind == FileKind::BrokenSymlink {
        return "inode/symlink".into();
    }
    let (mime, uncertain) = gio::content_type_guess(Some(name), None::<&[u8]>);
    match builtin_type(name) {
        Some(b) if uncertain || mime == UNKNOWN_MIME => b.into(),
        _ => mime.into(),
    }
}

/// Type of sockets, pipes and device nodes, from the file type bits of `mode`.
pub fn special_mime(mode: u32) -> &'static str {
    match mode & libc::S_IFMT {
        libc::S_IFIFO => "inode/fifo",
        libc::S_IFSOCK => "inode/socket",
        libc::S_IFCHR => "inode/chardevice",
        libc::S_IFBLK => "inode/blockdevice",
        _ => UNKNOWN_MIME,
    }
}

/// Determines the MIME type from the name and the first bytes of a regular file.
pub fn sniff_mime_sync(path: &Path, name: &str) -> Option<String> {
    use std::os::unix::fs::OpenOptionsExt;
    // Opening a pipe would otherwise wait for a writer.
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut data = Vec::with_capacity(4096);
    f.take(4096).read_to_end(&mut data).ok()?;

    let (by_name, uncertain) = gio::content_type_guess(Some(name), None::<&[u8]>);
    if !uncertain && by_name != UNKNOWN_MIME {
        return Some(by_name.into());
    }
    if data.is_empty() {
        return Some(builtin_type(name).unwrap_or("text/plain").into());
    }
    let is_text = !data.contains(&0);
    match builtin_type(name) {
        // `.ts` is also used by MPEG transport streams, which are binary.
        Some(b) if is_text == b.starts_with("text/") => Some(b.into()),
        _ => Some(gio::content_type_guess(Some(name), &data[..]).0.into()),
    }
}

/// Reads the start of the file for precise detection, on the blocking pool.
pub async fn sniff_file_mime(path: &Path, name: &str, kind: FileKind, is_dir: bool) -> String {
    if is_dir || !matches!(kind, FileKind::Regular | FileKind::Symlink) {
        return guess_mime(name, kind, is_dir);
    }
    let (path, owned) = (path.to_path_buf(), name.to_string());
    tokio::task::spawn_blocking(move || sniff_mime_sync(&path, &owned))
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| guess_mime(name, kind, is_dir))
}

/// Human-readable type such as "PNG image", cached because looking it up reads a file.
pub fn type_description(mime: &str) -> Arc<str> {
    static CACHE: OnceLock<RwLock<HashMap<String, Arc<str>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(d) = cache.read().get(mime) {
        return d.clone();
    }
    let text = gio::content_type_get_description(mime);
    let mut chars = text.chars();
    let text: Arc<str> = match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()).into(),
        None => mime.into(),
    };
    cache.write().entry(mime.to_string()).or_insert(text).clone()
}

/// Icon every theme has for the given kind of file.
pub fn icon_name_for(mime: &str, kind: FileKind, is_dir: bool, is_executable: bool) -> String {
    if is_dir {
        return "folder".into();
    }
    if kind == FileKind::BrokenSymlink {
        return "dialog-warning".into();
    }
    if is_executable && matches!(mime, UNKNOWN_MIME | "application/x-executable" | "application/x-sharedlib") {
        return "application-x-executable".into();
    }
    match gio::content_type_get_generic_icon_name(mime).as_deref() {
        // Not part of the icon naming specification, so themes may lack it.
        None | Some("application-x-generic") => "text-x-generic".into(),
        Some(n) => n.into(),
    }
}

/// Whether the file's content is text an editor or preview can show.
pub fn is_text_type(mime: &str) -> bool {
    mime.starts_with("text/") || gio::content_type_is_a(mime, "text/plain")
}

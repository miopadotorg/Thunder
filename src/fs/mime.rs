// src/fs/mime.rs — Fast magic-byte header sniffer + extension fallback & Freedesktop icons
use std::path::Path;

use crate::fs::FileKind;

/// Guess MIME type from filename extension (zero I/O, safe for 100k+ directory listings).
pub fn guess_mime_fast(name: &str, kind: FileKind) -> &'static str {
    if kind == FileKind::Directory {
        return "inode/directory";
    }
    if kind == FileKind::BrokenSymlink {
        return "inode/symlink";
    }

    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        return "application/gzip";
    }
    if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        return "application/x-xz";
    }
    if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") {
        return "application/x-bzip2";
    }

    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        // Images
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "tif" | "tiff" => "image/tiff",
        "avif" => "image/avif",

        // Archives
        "zip" | "whl" | "jar" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "xz" => "application/x-xz",
        "bz2" => "application/x-bzip2",
        "zst" => "application/zstd",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",

        // Documents
        "pdf" => "application/pdf",
        "doc" | "docx" => "application/msword",
        "xls" | "xlsx" => "application/vnd.ms-excel",
        "ppt" | "pptx" => "application/vnd.ms-powerpoint",
        "odt" => "application/vnd.oasis.opendocument.text",

        // Audio
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "m4a" | "aac" => "audio/mp4",

        // Video
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",

        // Code & text
        "rs" => "text/x-rust",
        "py" => "text/x-python",
        "js" | "mjs" | "cjs" => "text/javascript",
        "ts" | "tsx" => "text/typescript",
        "c" | "h" => "text/x-c",
        "cpp" | "cc" | "cxx" | "hpp" => "text/x-c++",
        "go" => "text/x-go",
        "java" => "text/x-java",
        "sh" | "bash" | "zsh" => "text/x-script",
        "json" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "text/yaml",
        "xml" | "ui" => "application/xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" | "csv" | "ini" | "conf" | "cfg" => "text/plain",

        // Binaries & DBs
        "so" | "bin" | "elf" => "application/x-executable",
        "db" | "sqlite" | "sqlite3" => "application/x-sqlite3",
        "deb" => "application/vnd.debian.binary-package",
        "rpm" => "application/x-rpm",
        "desktop" => "application/x-desktop",

        _ => "application/octet-stream",
    }
}

/// Inspect magic bytes (up to 512 bytes) for accurate MIME detection on background threads.
pub fn sniff_magic_bytes(header: &[u8]) -> Option<&'static str> {
    if header.len() >= 8 && &header[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if header.len() >= 3 && &header[..3] == b"\xff\xd8\xff" {
        return Some("image/jpeg");
    }
    if header.len() >= 6 && (&header[..6] == b"GIF87a" || &header[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if header.len() >= 4 && &header[..4] == b"%PDF" {
        return Some("application/pdf");
    }
    if header.len() >= 4 && (&header[..4] == b"PK\x03\x04" || &header[..4] == b"PK\x05\x06") {
        return Some("application/zip");
    }
    if header.len() >= 2 && &header[..2] == b"\x1f\x8b" {
        return Some("application/gzip");
    }
    if header.len() >= 262 && &header[257..262] == b"ustar" {
        return Some("application/x-tar");
    }
    if header.len() >= 4 && &header[..4] == b"\x7fELF" {
        return Some("application/x-executable");
    }
    if header.len() >= 4 && &header[..4] == b"fLaC" {
        return Some("audio/flac");
    }
    if header.len() >= 4 && &header[..4] == b"OggS" {
        return Some("audio/ogg");
    }
    if header.len() >= 3 && &header[..3] == b"ID3" {
        return Some("audio/mpeg");
    }
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        return Some("video/mp4");
    }
    if header.len() >= 16 && &header[..16] == b"SQLite format 3\0" {
        return Some("application/x-sqlite3");
    }
    if header.starts_with(b"#!") {
        return Some("text/x-script");
    }
    if header.starts_with(b"<?xml") || header.starts_with(b"<svg") {
        return Some("application/xml");
    }
    if !header.is_empty() && !header.contains(&0) && std::str::from_utf8(header).is_ok() {
        return Some("text/plain");
    }
    None
}

/// Async header-based MIME sniff for properties/custom-action precision.
pub async fn sniff_file_mime(path: &Path, name: &str, kind: FileKind) -> String {
    if kind != FileKind::Regular && kind != FileKind::Symlink {
        return guess_mime_fast(name, kind).to_string();
    }
    let path_owned = path.to_path_buf();
    let magic = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut f = std::fs::File::open(path_owned).ok()?;
        let mut buf = [0u8; 512];
        let n = f.read(&mut buf).ok()?;
        sniff_magic_bytes(&buf[..n])
    })
    .await
    .ok()
    .flatten();

    magic
        .unwrap_or_else(|| guess_mime_fast(name, kind))
        .to_string()
}

/// Maps MIME type and entry kind to standard Freedesktop icon-theme names.
pub fn icon_name_for(mime: &str, kind: FileKind, is_executable: bool) -> &'static str {
    match kind {
        FileKind::Directory => "folder",
        FileKind::BrokenSymlink => "dialog-warning",
        _ => {
            if mime.starts_with("image/") {
                "image-x-generic"
            } else if mime.starts_with("audio/") {
                "audio-x-generic"
            } else if mime.starts_with("video/") {
                "video-x-generic"
            } else if mime == "application/pdf" {
                "application-pdf"
            } else if mime.contains("zip")
                || mime.contains("tar")
                || mime.contains("gzip")
                || mime.contains("xz")
                || mime.contains("bzip2")
                || mime.contains("zstd")
                || mime.contains("7z")
                || mime.contains("rar")
            {
                "package-x-generic"
            } else if mime == "text/x-script"
                || mime == "text/x-rust"
                || mime == "text/x-python"
                || mime == "text/javascript"
                || mime == "text/typescript"
                || mime == "text/x-c"
                || mime == "text/x-c++"
                || mime == "text/x-go"
                || mime == "text/x-java"
                || mime == "application/json"
                || mime == "application/toml"
                || mime == "application/xml"
            {
                "text-x-script"
            } else if mime.starts_with("text/") {
                "text-x-generic"
            } else if is_executable || mime == "application/x-executable" {
                "application-x-executable"
            } else if kind == FileKind::Symlink {
                "emblem-symbolic-link"
            } else {
                "text-x-generic"
            }
        }
    }
}

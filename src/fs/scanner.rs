// src/fs/scanner.rs — Non-blocking batched directory scanner, statvfs, and path completion
use std::ffi::{CString, OsStr};
use std::fs::Metadata;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::error::{Result, ThunderError};
use crate::fs::mime::{guess_mime, icon_name_for, sniff_mime_sync, special_mime, UNKNOWN_MIME};
use crate::fs::{DiskUsage, FileEntry, FileKind, UNKNOWN_TIME};

pub const SCAN_BATCH_SIZE: usize = 256;

/// Files without a telling name are opened to find out their type, up to this many per listing.
const MAX_SNIFFED: usize = 500;

#[derive(Debug)]
pub enum ScanEvent {
    Batch(Vec<FileEntry>),
    Done { total: usize },
    Error(ThunderError),
}

/// Streams directory entries in chunks so listings with 100k+ files never stall the UI.
///
/// The whole listing runs on one blocking thread. With `remote_timeout`, a file server that does
/// not answer for that long ends the scan with `NetworkTimeout`.
pub async fn scan_directory_batched(
    dir: PathBuf,
    show_hidden: bool,
    remote_timeout: Option<Duration>,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<ScanEvent>,
) {
    let beat = Arc::new(AtomicU64::new(0));
    let gave_up = Arc::new(AtomicBool::new(false));
    let mut job = tokio::task::spawn_blocking({
        let (dir, tx, beat, gave_up) = (dir.clone(), tx.clone(), beat.clone(), gave_up.clone());
        let sniff = remote_timeout.is_none();
        move || {
            let stop = || cancel.load(Ordering::Relaxed) || gave_up.load(Ordering::Relaxed);
            scan_sync(&dir, show_hidden, sniff, &stop, &beat, &tx);
        }
    });
    let Some(limit) = remote_timeout else {
        let _ = job.await;
        return;
    };
    let mut last = 0;
    while tokio::time::timeout(limit, &mut job).await.is_err() {
        let now = beat.load(Ordering::Relaxed);
        // An odd value means the thread waits for the receiver, not for the file server.
        if now == last && now % 2 == 0 {
            gave_up.store(true, Ordering::Relaxed);
            let timeout_ms = limit.as_millis() as u64;
            let _ = tx.send(ScanEvent::Error(ThunderError::NetworkTimeout { path: dir, timeout_ms })).await;
            return;
        }
        last = now;
    }
}

fn scan_sync(
    dir: &Path,
    show_hidden: bool,
    sniff: bool,
    stop: &dyn Fn() -> bool,
    beat: &AtomicU64,
    tx: &async_channel::Sender<ScanEvent>,
) {
    if stop() {
        return;
    }
    let send = |e: ScanEvent| {
        beat.fetch_add(1, Ordering::Relaxed);
        let ok = tx.send_blocking(e).is_ok();
        beat.fetch_add(1, Ordering::Relaxed);
        ok
    };
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            send(ScanEvent::Error(ThunderError::from_io(dir, e)));
            return;
        }
    };
    let listed = hidden_list(dir);
    let mut sniffs = if sniff { MAX_SNIFFED } else { 0 };
    let mut batch = Vec::with_capacity(SCAN_BATCH_SIZE);
    let mut total = 0;
    for entry in read_dir {
        if stop() {
            return;
        }
        beat.fetch_add(2, Ordering::Relaxed);
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                send(ScanEvent::Error(ThunderError::from_io(dir, e)));
                break;
            }
        };
        let name = entry.file_name();
        let hidden = is_hidden_name(&name, &listed);
        if hidden && !show_hidden {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => Some(m),
            // Deleted since it was listed.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => None,
        };
        batch.push(build_entry(entry.path(), meta, hidden, &mut sniffs));
        total += 1;
        if batch.len() >= SCAN_BATCH_SIZE {
            let chunk = std::mem::replace(&mut batch, Vec::with_capacity(SCAN_BATCH_SIZE));
            if !send(ScanEvent::Batch(chunk)) {
                return; // The user navigated away.
            }
        }
    }
    if !batch.is_empty() && !send(ScanEvent::Batch(batch)) {
        return;
    }
    send(ScanEvent::Done { total });
}

/// Names a folder's `.hidden` file asks to hide.
pub fn hidden_list(dir: &Path) -> Vec<Vec<u8>> {
    let path = dir.join(".hidden");
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() && m.len() < 1 << 20 => {}
        _ => return Vec::new(),
    }
    let data = std::fs::read(path).unwrap_or_default();
    data.split(|&b| b == b'\n').filter(|l| !l.is_empty()).map(<[u8]>::to_vec).collect()
}

pub fn is_hidden_name(name: &OsStr, listed: &[Vec<u8>]) -> bool {
    let n = name.as_bytes();
    n.starts_with(b".") || listed.iter().any(|l| l == n)
}

/// Reads a single entry again, for example after it changed. `None` if it no longer exists.
pub fn read_entry(path: &Path) -> Option<FileEntry> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => None,
        Err(_) => return None,
    };
    let name = path.file_name()?;
    let hidden = is_hidden_name(name, &path.parent().map(hidden_list).unwrap_or_default());
    Some(build_entry(path.to_path_buf(), meta, hidden, &mut 1))
}

/// Builds the entry for `path` from its own metadata (not that of a link's target).
pub fn build_entry(path: PathBuf, lmeta: Option<Metadata>, is_hidden: bool, sniffs: &mut usize) -> FileEntry {
    let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
    let mut symlink_target = None;
    let (kind, meta) = match lmeta {
        Some(m) if m.file_type().is_symlink() => {
            symlink_target = std::fs::read_link(&path).ok().map(|p| p.to_string_lossy().into_owned());
            match std::fs::metadata(&path) {
                Ok(target) => (FileKind::Symlink, Some(target)),
                Err(_) => (FileKind::BrokenSymlink, Some(m)),
            }
        }
        Some(m) if m.is_dir() => (FileKind::Directory, Some(m)),
        Some(m) if m.is_file() => (FileKind::Regular, Some(m)),
        other => (FileKind::Other, other),
    };
    let is_dir = kind != FileKind::BrokenSymlink && meta.as_ref().is_some_and(|m| m.is_dir());
    let is_file = meta.as_ref().is_some_and(|m| m.is_file());
    let mode = meta.as_ref().map_or(0, |m| m.mode());
    let size_bytes = meta.as_ref().filter(|_| is_dir || is_file).map_or(0, |m| m.len());

    let mut mime = if is_dir || is_file || kind == FileKind::BrokenSymlink {
        guess_mime(&name, kind, is_dir)
    } else {
        special_mime(mode).to_string()
    };
    if is_file && mime == UNKNOWN_MIME {
        // The target of a link often has a more telling name.
        if let Some(t) = symlink_target.as_deref().and_then(|t| Path::new(t).file_name()) {
            mime = guess_mime(&t.to_string_lossy(), kind, false);
        }
        if mime == UNKNOWN_MIME && *sniffs > 0 {
            *sniffs -= 1;
            mime = sniff_mime_sync(&path, &name).unwrap_or(mime);
        }
    }
    let is_executable = is_file && mode & 0o111 != 0;
    FileEntry {
        icon_name: icon_name_for(&mime, kind, is_dir, is_executable),
        name,
        path,
        kind,
        is_dir,
        size_bytes,
        modified_ts: meta.map_or(UNKNOWN_TIME, |m| m.mtime()),
        mode,
        mime,
        symlink_target,
        is_hidden,
        is_executable,
    }
}

/// Non-blocking `statvfs` disk space query executed on the blocking pool.
pub async fn query_disk_usage(path: PathBuf) -> Result<DiskUsage> {
    tokio::task::spawn_blocking(move || query_disk_usage_sync(&path))
        .await
        .map_err(|e| ThunderError::Config(format!("statvfs join failed: {e}")))?
}

pub fn query_disk_usage_sync(path: &Path) -> Result<DiskUsage> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| ThunderError::Config(format!("Invalid path bytes: {e}")))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(ThunderError::from_io(
            path,
            std::io::Error::last_os_error(),
        ));
    }
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Ok(DiskUsage {
        total_bytes: stat.f_blocks as u64 * frsize,
        free_bytes: stat.f_bfree as u64 * frsize,
        available_bytes: stat.f_bavail as u64 * frsize,
    })
}

/// Completions for the start of a path typed in the location bar, folders first.
pub async fn complete_path_prefix(prefix: String, max_results: usize) -> Vec<String> {
    tokio::task::spawn_blocking(move || {
        let expanded = expand_tilde(&prefix);
        let (dir, partial) = match expanded.rfind('/') {
            Some(i) => expanded.split_at(i + 1),
            None => return Vec::new(),
        };
        let partial_lower = partial.to_lowercase();
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut results = Vec::new();
        for entry in rd.flatten() {
            // A name that is not valid Unicode cannot be typed.
            let Ok(name) = entry.file_name().into_string() else { continue };
            if name.starts_with('.') && !partial.starts_with('.') {
                continue;
            }
            if !name.to_lowercase().starts_with(&partial_lower) {
                continue;
            }
            let is_dir = match entry.file_type() {
                Ok(t) if t.is_symlink() => entry.path().is_dir(),
                Ok(t) => t.is_dir(),
                Err(_) => false,
            };
            let slash = if is_dir { "/" } else { "" };
            results.push((!is_dir, format!("{dir}{name}{slash}")));
        }
        results.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| crate::fs::natural_cmp(&a.1, &b.1)));
        results.truncate(max_results);
        results.into_iter().map(|r| r.1).collect()
    })
    .await
    .unwrap_or_default()
}

pub fn expand_tilde(input: &str) -> String {
    if input == "~" {
        if let Some(h) = dirs::home_dir() {
            return h.to_string_lossy().into_owned();
        }
    } else if let Some(rest) = input.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest).to_string_lossy().into_owned();
        }
    }
    input.to_string()
}

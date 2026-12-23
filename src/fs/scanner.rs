// src/fs/scanner.rs — Non-blocking batched directory scanner, statvfs, and path completion
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::error::{Result, ThunderError};
use crate::fs::mime::{guess_mime_fast, icon_name_for};
use crate::fs::{DiskUsage, FileEntry, FileKind};

pub const SCAN_BATCH_SIZE: usize = 256;

#[derive(Debug)]
pub enum ScanEvent {
    Batch(Vec<FileEntry>),
    Done { total: usize },
    Error(ThunderError),
}

/// Streams directory entries in chunks of 256 to prevent UI thread starvation
/// on directories containing 100k+ files.
///
/// Uses `symlink_metadata` first so broken symlinks never abort or stall a scan.
pub async fn scan_directory_batched(
    dir: PathBuf,
    show_hidden: bool,
    remote_timeout: Option<Duration>,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<ScanEvent>,
) {
    let open_res = match remote_timeout {
        Some(dur) => match tokio::time::timeout(dur, tokio::fs::read_dir(&dir)).await {
            Ok(res) => res,
            Err(_) => {
                let _ = tx
                    .send(ScanEvent::Error(ThunderError::NetworkTimeout {
                        path: dir,
                        timeout_ms: dur.as_millis() as u64,
                    }))
                    .await;
                return;
            }
        },
        None => tokio::fs::read_dir(&dir).await,
    };

    let mut read_dir = match open_res {
        Ok(rd) => rd,
        Err(e) => {
            let _ = tx.send(ScanEvent::Error(ThunderError::from_io(dir, e))).await;
            return;
        }
    };

    let mut batch = Vec::with_capacity(SCAN_BATCH_SIZE);
    let mut total = 0usize;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }

        let next_res = match remote_timeout {
            Some(dur) => match tokio::time::timeout(dur, read_dir.next_entry()).await {
                Ok(r) => r,
                Err(_) => {
                    let _ = tx
                        .send(ScanEvent::Error(ThunderError::NetworkTimeout {
                            path: dir,
                            timeout_ms: dur.as_millis() as u64,
                        }))
                        .await;
                    return;
                }
            },
            None => read_dir.next_entry().await,
        };

        let entry = match next_res {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(e) => {
                let _ = tx.send(ScanEvent::Error(ThunderError::from_io(&dir, e))).await;
                break;
            }
        };

        let file_name = entry.file_name();
        let name = file_name.to_string_lossy().into_owned();
        let is_hidden = name.starts_with('.');
        if !show_hidden && is_hidden {
            continue;
        }

        let path = entry.path();
        let file_entry = build_entry(name, path).await;
        batch.push(file_entry);
        total += 1;

        if batch.len() >= SCAN_BATCH_SIZE {
            let chunk = std::mem::replace(&mut batch, Vec::with_capacity(SCAN_BATCH_SIZE));
            if tx.send(ScanEvent::Batch(chunk)).await.is_err() {
                return; // UI navigated away or dropped receiver
            }
        }
    }

    if !batch.is_empty() && tx.send(ScanEvent::Batch(batch)).await.is_err() {
        return;
    }
    let _ = tx.send(ScanEvent::Done { total }).await;
}

/// Builds a `FileEntry` safely handling symlinks, broken symlinks, and permission errors.
pub async fn build_entry(name: String, path: PathBuf) -> FileEntry {
    let lmeta = tokio::fs::symlink_metadata(&path).await.ok();
    let is_hidden = name.starts_with('.');

    let (kind, is_dir, size_bytes, modified_ts, mode, symlink_target) = match lmeta {
        Some(ref lm) if lm.file_type().is_symlink() => {
            let target = tokio::fs::read_link(&path)
                .await
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            match tokio::fs::metadata(&path).await {
                Ok(tmeta) => {
                    let is_d = tmeta.is_dir();
                    let m = tmeta.permissions().mode();
                    let ts = meta_mtime(&tmeta);
                    (FileKind::Symlink, is_d, tmeta.len(), ts, m, target)
                }
                Err(_) => {
                    let m = lm.permissions().mode();
                    let ts = meta_mtime(lm);
                    (FileKind::BrokenSymlink, false, 0, ts, m, target)
                }
            }
        }
        Some(ref lm) => {
            let ft = lm.file_type();
            let kind = if ft.is_dir() {
                FileKind::Directory
            } else if ft.is_file() {
                FileKind::Regular
            } else {
                FileKind::Other
            };
            let m = lm.permissions().mode();
            let ts = meta_mtime(lm);
            (kind, ft.is_dir(), lm.len(), ts, m, None)
        }
        None => (FileKind::Other, false, 0, 0, 0, None),
    };

    let is_executable = !is_dir && (mode & 0o111 != 0);
    let mime = guess_mime_fast(&name, kind).to_string();
    let icon_name = icon_name_for(&mime, kind, is_executable).to_string();

    FileEntry {
        name,
        path,
        kind,
        is_dir,
        size_bytes,
        modified_ts,
        mode,
        mime,
        icon_name,
        symlink_target,
        is_hidden,
        is_executable,
    }
}

fn meta_mtime(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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

/// Async path prefix tab-completion for the `Ctrl+L` editable pathbar.
pub async fn complete_path_prefix(prefix: String, max_results: usize) -> Vec<String> {
    tokio::task::spawn_blocking(move || {
        let expanded = expand_tilde(&prefix);
        let p = Path::new(&expanded);
        let (dir, partial) = if expanded.ends_with('/') {
            (p.to_path_buf(), "")
        } else {
            let parent = p
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("/"));
            let file = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            (parent.to_path_buf(), file)
        };

        let partial_lower = partial.to_lowercase();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut results = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && !partial.starts_with('.') {
                continue;
            }
            if name.to_lowercase().starts_with(&partial_lower) {
                let mut full = dir.join(&name).to_string_lossy().into_owned();
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && !full.ends_with('/') {
                    full.push('/');
                }
                results.push(full);
            }
        }
        results.sort_by_key(|a| a.to_lowercase());
        results.truncate(max_results);
        results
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

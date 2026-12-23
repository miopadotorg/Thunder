// src/fs/search.rs — Instant fuzzy scorer + cancellable recursive async search
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use walkdir::WalkDir;

use crate::fs::mime::{guess_mime_fast, icon_name_for};
use crate::fs::{FileEntry, FileKind};

pub const SEARCH_BATCH_SIZE: usize = 64;

#[derive(Debug)]
pub enum SearchEvent {
    Batch(Vec<FileEntry>),
    Done { matched: usize, scanned: usize },
}

/// Case-insensitive subsequence fuzzy scorer.
/// Awards bonuses for prefix matches, word boundaries (`_`, `-`, `.`, `/`, space),
/// camelCase transitions, and consecutive character runs.
pub fn fuzzy_score(pattern: &str, candidate: &str) -> Option<i32> {
    if pattern.is_empty() {
        return Some(0);
    }
    let pat: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let cand_raw: Vec<char> = candidate.chars().collect();
    let cand: Vec<char> = cand_raw.iter().map(|c| c.to_ascii_lowercase()).collect();

    let mut pi = 0usize;
    let mut score: i32 = 0;
    let mut last_match: Option<usize> = None;

    for (ci, &ch) in cand.iter().enumerate() {
        if pi >= pat.len() {
            break;
        }
        if ch == pat[pi] {
            let mut bonus = 10;
            if ci == 0 {
                bonus += 18;
            } else {
                let prev = cand_raw[ci - 1];
                if matches!(prev, '_' | '-' | '.' | '/' | ' ') {
                    bonus += 14;
                } else if prev.is_ascii_lowercase() && cand_raw[ci].is_ascii_uppercase() {
                    bonus += 10;
                }
            }
            if let Some(prev_idx) = last_match {
                if ci == prev_idx + 1 {
                    bonus += 15;
                } else {
                    bonus -= ((ci - prev_idx - 1) as i32).min(8);
                }
            } else {
                bonus -= (ci as i32).min(10);
            }
            score += bonus;
            last_match = Some(ci);
            pi += 1;
        }
    }

    if pi == pat.len() {
        // Favor shorter exact filenames.
        score -= (cand.len().saturating_sub(pat.len()) as i32).min(20);
        Some(score)
    } else {
        None
    }
}

/// Performs a recursive fuzzy search on a blocking pool thread, streaming matched
/// entries in chunks of 64 and aborting immediately when `cancel` is set.
pub async fn recursive_search_async(
    root: PathBuf,
    query: String,
    show_hidden: bool,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<SearchEvent>,
) {
    let _ = tokio::task::spawn_blocking(move || {
        let mut batch = Vec::with_capacity(SEARCH_BATCH_SIZE);
        let mut matched = 0usize;
        let mut scanned = 0usize;

        let walker = WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                if !show_hidden {
                    let hidden = e
                        .file_name()
                        .to_str()
                        .map(|n| n.starts_with('.'))
                        .unwrap_or(false);
                    if hidden {
                        return false;
                    }
                }
                true
            });

        for item in walker {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let Ok(entry) = item else {
                continue;
            };
            if entry.depth() == 0 {
                continue;
            }
            scanned += 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            if fuzzy_score(&query, &name).is_none() {
                continue;
            }

            let meta = entry.metadata().ok();
            let ft = entry.file_type();
            let kind = if ft.is_dir() {
                FileKind::Directory
            } else if ft.is_symlink() {
                if std::fs::metadata(entry.path()).is_ok() {
                    FileKind::Symlink
                } else {
                    FileKind::BrokenSymlink
                }
            } else if ft.is_file() {
                FileKind::Regular
            } else {
                FileKind::Other
            };
            let is_dir = kind == FileKind::Directory;
            let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_ts = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.as_ref().map(|m| m.permissions().mode()).unwrap_or(0)
            };
            let is_hidden = name.starts_with('.');
            let is_executable = !is_dir && (mode & 0o111 != 0);
            let mime = guess_mime_fast(&name, kind).to_string();
            let icon_name = icon_name_for(&mime, kind, is_executable).to_string();

            batch.push(FileEntry {
                name,
                path: entry.path().to_path_buf(),
                kind,
                is_dir,
                size_bytes,
                modified_ts,
                mode,
                mime,
                icon_name,
                symlink_target: None,
                is_hidden,
                is_executable,
            });
            matched += 1;

            if batch.len() >= SEARCH_BATCH_SIZE {
                let chunk = std::mem::replace(&mut batch, Vec::with_capacity(SEARCH_BATCH_SIZE));
                if tx.send_blocking(SearchEvent::Batch(chunk)).is_err() {
                    return;
                }
            }
        }

        if !batch.is_empty() && tx.send_blocking(SearchEvent::Batch(batch)).is_err() {
            return;
        }
        let _ = tx.send_blocking(SearchEvent::Done { matched, scanned });
    })
    .await;
}

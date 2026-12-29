// src/fs/search.rs — Instant fuzzy scorer + cancellable recursive async search
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use walkdir::WalkDir;

use crate::fs::scanner::{build_entry, is_hidden_name};
use crate::fs::FileEntry;

pub const SEARCH_BATCH_SIZE: usize = 64;

#[derive(Debug)]
pub enum SearchEvent {
    Batch(Vec<FileEntry>),
    Done { matched: usize, scanned: usize },
}

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Scores `candidate` against every word of `pattern`; all of them have to match, in any order.
pub fn fuzzy_score(pattern: &str, candidate: &str) -> Option<i32> {
    let cand: Vec<char> = candidate.chars().collect();
    pattern.split_whitespace().map(|word| score_word(word, &cand)).sum()
}

/// Case-insensitive subsequence fuzzy scorer.
/// Awards bonuses for prefix matches, word boundaries (`_`, `-`, `.`, `/`, space),
/// camelCase transitions, and consecutive character runs.
fn score_word(word: &str, cand_raw: &[char]) -> Option<i32> {
    let pat: Vec<char> = word.chars().map(fold).collect();
    let cand: Vec<char> = cand_raw.iter().copied().map(fold).collect();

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
                } else if prev.is_lowercase() && cand_raw[ci].is_uppercase() {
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
        let mut last_sent = Instant::now();

        let walker = WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                // Kernel interfaces are endless and hold no files anyone looks for.
                let kernel = |p: &std::path::Path| ["/proc", "/sys", "/dev"].iter().any(|k| p == std::path::Path::new(k));
                e.depth() == 0
                    || (show_hidden || !is_hidden_name(e.file_name(), &[])) && !kernel(e.path())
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
            if fuzzy_score(&query, &entry.file_name().to_string_lossy()).is_none() {
                continue;
            }
            let meta = std::fs::symlink_metadata(entry.path()).ok();
            let hidden = is_hidden_name(entry.file_name(), &[]);
            batch.push(build_entry(entry.into_path(), meta, hidden, &mut 0));
            matched += 1;

            // The first matches should show up at once, even when they are rare.
            if batch.len() >= SEARCH_BATCH_SIZE || last_sent.elapsed() > Duration::from_millis(150) {
                last_sent = Instant::now();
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

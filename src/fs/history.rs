// src/fs/history.rs — Reversible Undo/Redo stack for file operations (Ctrl+Z / Ctrl+Shift+Z)
use std::path::PathBuf;

use parking_lot::Mutex;

use crate::error::Result;
use crate::fs::trash::{move_to_trash, restore_from_trash};

#[derive(Debug, Clone)]
pub enum UndoEntry {
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    BulkRename {
        /// `(original_path, new_path)` pairs
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Mkdir {
        path: PathBuf,
    },
    Trash {
        /// `(original_path, trash_name)` pairs
        items: Vec<(PathBuf, String)>,
        trash_root: PathBuf,
    },
    Move {
        /// `(original_path, moved_path)` pairs
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Copy {
        /// Created destination paths (deleted on Undo)
        created: Vec<PathBuf>,
    },
}

impl UndoEntry {
    pub fn label(&self) -> &'static str {
        match self {
            UndoEntry::Rename { .. } => "Rename",
            UndoEntry::BulkRename { .. } => "Bulk Rename",
            UndoEntry::Mkdir { .. } => "Create Folder",
            UndoEntry::Trash { .. } => "Move to Trash",
            UndoEntry::Move { .. } => "Move",
            UndoEntry::Copy { .. } => "Copy",
        }
    }
}

const MAX_HISTORY: usize = 64;

#[derive(Default)]
pub struct UndoHistory {
    undo_stack: Mutex<Vec<UndoEntry>>,
    redo_stack: Mutex<Vec<UndoEntry>>,
}

impl UndoHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, entry: UndoEntry) {
        let mut undo = self.undo_stack.lock();
        undo.push(entry);
        if undo.len() > MAX_HISTORY {
            undo.remove(0);
        }
        self.redo_stack.lock().clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.lock().is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.lock().is_empty()
    }

    pub fn peek_undo_label(&self) -> Option<&'static str> {
        self.undo_stack.lock().last().map(UndoEntry::label)
    }

    pub fn peek_redo_label(&self) -> Option<&'static str> {
        self.redo_stack.lock().last().map(UndoEntry::label)
    }

    /// Reverses the most recent operation and moves its inverse onto the redo stack.
    pub async fn undo(&self) -> Result<Option<(&'static str, Vec<PathBuf>)>> {
        let entry = self.undo_stack.lock().pop();
        let Some(entry) = entry else {
            return Ok(None);
        };
        let label = entry.label();
        let mut dirty = Vec::new();

        match entry {
            UndoEntry::Rename { from, to } => {
                tokio::fs::rename(&to, &from)
                    .await
                    .map_err(|e| crate::error::ThunderError::from_io(&to, e))?;
                if let Some(p) = from.parent() {
                    dirty.push(p.to_path_buf());
                }
                self.redo_stack.lock().push(UndoEntry::Rename { from, to });
            }
            UndoEntry::BulkRename { pairs } => {
                let mut reversed: Vec<(PathBuf, PathBuf)> =
                    pairs.iter().map(|(o, n)| (n.clone(), o.clone())).collect();
                reversed.reverse();
                // Two-phase temp rename to stay cyclic-safe
                let pid = std::process::id();
                let mut staged = Vec::with_capacity(reversed.len());
                for (i, (src, dst)) in reversed.iter().enumerate() {
                    let parent = src.parent().unwrap_or_else(|| std::path::Path::new("/"));
                    let tmp = parent.join(format!(".thunder-undo-{pid}-{i}.tmp"));
                    tokio::fs::rename(src, &tmp)
                        .await
                        .map_err(|e| crate::error::ThunderError::from_io(src, e))?;
                    staged.push((tmp, dst.clone()));
                }
                for (tmp, dst) in staged {
                    tokio::fs::rename(&tmp, &dst)
                        .await
                        .map_err(|e| crate::error::ThunderError::from_io(&dst, e))?;
                    if let Some(p) = dst.parent() {
                        dirty.push(p.to_path_buf());
                    }
                }
                self.redo_stack.lock().push(UndoEntry::BulkRename { pairs });
            }
            UndoEntry::Mkdir { path } => {
                tokio::fs::remove_dir(&path)
                    .await
                    .map_err(|e| crate::error::ThunderError::from_io(&path, e))?;
                if let Some(p) = path.parent() {
                    dirty.push(p.to_path_buf());
                }
                self.redo_stack.lock().push(UndoEntry::Mkdir { path });
            }
            UndoEntry::Trash { items, trash_root } => {
                let mut restored_paths = Vec::new();
                for (orig, tname) in &items {
                    if let Ok(r) = restore_from_trash(&trash_root, tname).await {
                        if let Some(p) = r.parent() {
                            dirty.push(p.to_path_buf());
                        }
                        restored_paths.push((orig.clone(), tname.clone()));
                    }
                }
                self.redo_stack.lock().push(UndoEntry::Trash {
                    items: restored_paths,
                    trash_root,
                });
            }
            UndoEntry::Move { pairs } => {
                for (orig, moved) in pairs.iter().rev() {
                    tokio::fs::rename(moved, orig)
                        .await
                        .map_err(|e| crate::error::ThunderError::from_io(moved, e))?;
                    if let Some(p) = orig.parent() {
                        dirty.push(p.to_path_buf());
                    }
                    if let Some(p) = moved.parent() {
                        dirty.push(p.to_path_buf());
                    }
                }
                self.redo_stack.lock().push(UndoEntry::Move { pairs });
            }
            UndoEntry::Copy { created } => {
                for p in &created {
                    let meta = tokio::fs::symlink_metadata(p).await;
                    if let Ok(m) = meta {
                        if m.is_dir() && !m.file_type().is_symlink() {
                            let _ = tokio::fs::remove_dir_all(p).await;
                        } else {
                            let _ = tokio::fs::remove_file(p).await;
                        }
                        if let Some(par) = p.parent() {
                            dirty.push(par.to_path_buf());
                        }
                    }
                }
                // Copy undo cannot recreate deleted bytes cleanly without keeping a snapshot,
                // so we intentionally do not push Copy back onto the redo stack.
            }
        }

        dirty.sort();
        dirty.dedup();
        Ok(Some((label, dirty)))
    }

    /// Re-applies the most recently undone operation.
    pub async fn redo(&self) -> Result<Option<(&'static str, Vec<PathBuf>)>> {
        let entry = self.redo_stack.lock().pop();
        let Some(entry) = entry else {
            return Ok(None);
        };
        let label = entry.label();
        let mut dirty = Vec::new();

        match entry {
            UndoEntry::Rename { from, to } => {
                tokio::fs::rename(&from, &to)
                    .await
                    .map_err(|e| crate::error::ThunderError::from_io(&from, e))?;
                if let Some(p) = to.parent() {
                    dirty.push(p.to_path_buf());
                }
                self.undo_stack.lock().push(UndoEntry::Rename { from, to });
            }
            UndoEntry::BulkRename { pairs } => {
                let pid = std::process::id();
                let mut staged = Vec::with_capacity(pairs.len());
                for (i, (orig, newp)) in pairs.iter().enumerate() {
                    let parent = orig.parent().unwrap_or_else(|| std::path::Path::new("/"));
                    let tmp = parent.join(format!(".thunder-redo-{pid}-{i}.tmp"));
                    tokio::fs::rename(orig, &tmp)
                        .await
                        .map_err(|e| crate::error::ThunderError::from_io(orig, e))?;
                    staged.push((tmp, newp.clone()));
                }
                for (tmp, newp) in staged {
                    tokio::fs::rename(&tmp, &newp)
                        .await
                        .map_err(|e| crate::error::ThunderError::from_io(&newp, e))?;
                    if let Some(p) = newp.parent() {
                        dirty.push(p.to_path_buf());
                    }
                }
                self.undo_stack.lock().push(UndoEntry::BulkRename { pairs });
            }
            UndoEntry::Mkdir { path } => {
                tokio::fs::create_dir_all(&path)
                    .await
                    .map_err(|e| crate::error::ThunderError::from_io(&path, e))?;
                if let Some(p) = path.parent() {
                    dirty.push(p.to_path_buf());
                }
                self.undo_stack.lock().push(UndoEntry::Mkdir { path });
            }
            UndoEntry::Trash { items, trash_root } => {
                let mut retrased = Vec::new();
                for (orig, _) in &items {
                    if let Ok(item) = move_to_trash(orig, &trash_root).await {
                        if let Some(p) = orig.parent() {
                            dirty.push(p.to_path_buf());
                        }
                        retrased.push((orig.clone(), item.trash_name));
                    }
                }
                self.undo_stack.lock().push(UndoEntry::Trash {
                    items: retrased,
                    trash_root,
                });
            }
            UndoEntry::Move { pairs } => {
                for (orig, moved) in &pairs {
                    tokio::fs::rename(orig, moved)
                        .await
                        .map_err(|e| crate::error::ThunderError::from_io(orig, e))?;
                    if let Some(p) = orig.parent() {
                        dirty.push(p.to_path_buf());
                    }
                    if let Some(p) = moved.parent() {
                        dirty.push(p.to_path_buf());
                    }
                }
                self.undo_stack.lock().push(UndoEntry::Move { pairs });
            }
            UndoEntry::Copy { .. } => {}
        }

        dirty.sort();
        dirty.dedup();
        Ok(Some((label, dirty)))
    }
}

// src/fs/history.rs — Reversible undo/redo stack for file operations (Ctrl+Z / Ctrl+Shift+Z).
// An entry only leaves its stack once it has been applied. Undo never replaces a file that has
// taken an old name, and never deletes a copy that was changed after it was made.
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

use crate::error::{Result, ThunderError};
use crate::fs::renamer::rename_pairs;
use crate::fs::trash::{move_to_trash_sync, restore_sync};
use crate::fs::util::{copy_tree, exists, move_merge, remove_tree, rename_entry, walk};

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
        /// `(source, created_copy)` pairs, listing only paths that did not exist before
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Link {
        /// `(link_target, link_path)` pairs
        links: Vec<(PathBuf, PathBuf)>,
    },
    /// Files produced from other data (new file, archive, extraction). Undo removes them.
    Create {
        label: &'static str,
        paths: Vec<PathBuf>,
    },
    /// One user action that needs several entries; undone last to first.
    Group(Vec<UndoEntry>),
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
            UndoEntry::Link { .. } => "Create Link",
            UndoEntry::Create { label, .. } => label,
            UndoEntry::Group(v) => v.first().map(UndoEntry::label).unwrap_or("Nothing"),
        }
    }

    /// Original paths of the items this entry moved to the trash.
    fn trashed(&self, out: &mut Vec<PathBuf>) {
        match self {
            UndoEntry::Trash { items, .. } => out.extend(items.iter().map(|(orig, _)| orig.clone())),
            UndoEntry::Group(entries) => entries.iter().for_each(|e| e.trashed(out)),
            _ => {}
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            UndoEntry::BulkRename { pairs }
            | UndoEntry::Move { pairs }
            | UndoEntry::Copy { pairs } => pairs.is_empty(),
            UndoEntry::Trash { items, .. } => items.is_empty(),
            UndoEntry::Link { links } => links.is_empty(),
            UndoEntry::Create { paths, .. } => paths.is_empty(),
            UndoEntry::Group(v) => v.iter().all(UndoEntry::is_empty),
            UndoEntry::Rename { .. } | UndoEntry::Mkdir { .. } => false,
        }
    }

    /// Items this entry gave a new path, as `(from, to)`.
    fn moves(&self, out: &mut Vec<(PathBuf, PathBuf)>) {
        match self {
            UndoEntry::Rename { from, to } => out.push((from.clone(), to.clone())),
            UndoEntry::BulkRename { pairs } | UndoEntry::Move { pairs } => out.extend(pairs.iter().cloned()),
            UndoEntry::Group(v) => v.iter().for_each(|e| e.moves(out)),
            _ => {}
        }
    }

    fn touched(&self, out: &mut Vec<PathBuf>) {
        let mut add = |p: &Path| out.extend(p.parent().map(Path::to_path_buf));
        match self {
            UndoEntry::Rename { from, to } => {
                add(from);
                add(to);
            }
            UndoEntry::BulkRename { pairs }
            | UndoEntry::Move { pairs }
            | UndoEntry::Copy { pairs } => pairs.iter().for_each(|(a, b)| {
                add(a);
                add(b);
            }),
            UndoEntry::Mkdir { path } => add(path),
            UndoEntry::Trash { items, .. } => items.iter().for_each(|(p, _)| add(p)),
            UndoEntry::Link { links } => links.iter().for_each(|(_, l)| add(l)),
            UndoEntry::Create { paths, .. } => paths.iter().for_each(|p| add(p)),
            UndoEntry::Group(v) => v.iter().for_each(|e| e.touched(out)),
        }
    }
}

const MAX_HISTORY: usize = 64;

#[derive(Clone)]
struct Recorded {
    entry: UndoEntry,
    /// When the operation finished; later changes to its results must not be thrown away.
    at: (i64, i64),
}

fn now() -> (i64, i64) {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_secs() as i64, d.subsec_nanos() as i64)
}

#[derive(Default)]
struct Stacks {
    undo: Mutex<Vec<Recorded>>,
    redo: Mutex<Vec<Recorded>>,
    /// Held while an entry is applied so two quick Ctrl+Z presses run one after the other.
    busy: Mutex<()>,
}

#[derive(Default)]
pub struct UndoHistory {
    inner: Arc<Stacks>,
}

impl UndoHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, entry: UndoEntry) {
        if entry.is_empty() {
            return;
        }
        let mut undo = self.inner.undo.lock();
        undo.push(Recorded { entry, at: now() });
        if undo.len() > MAX_HISTORY {
            undo.remove(0);
        }
        self.inner.redo.lock().clear();
    }

    /// Joins the entries of one operation, dropping empty ones. Returns false if none are left,
    /// so that nobody offers to undo this operation and undoes the one before it.
    pub fn push_all(&self, mut entries: Vec<UndoEntry>) -> bool {
        entries.retain(|e| !e.is_empty());
        match entries.len() {
            0 => return false,
            1 => self.push(entries.remove(0)),
            _ => self.push(UndoEntry::Group(entries)),
        }
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.inner.undo.lock().is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.inner.redo.lock().is_empty()
    }

    /// The renames and moves the next undo or redo is going to make, as `(from, to)`.
    pub fn next_moves(&self, redo: bool) -> Vec<(PathBuf, PathBuf)> {
        let stack = if redo { &self.inner.redo } else { &self.inner.undo };
        let mut moves = Vec::new();
        if let Some(r) = stack.lock().last() {
            r.entry.moves(&mut moves);
        }
        if !redo {
            moves.iter_mut().for_each(|(from, to)| std::mem::swap(from, to));
        }
        moves
    }

    /// Where items are going to show up after the next undo or redo: the targets of its moves,
    /// and what it takes out of the trash.
    pub fn next_arrivals(&self, redo: bool) -> Vec<PathBuf> {
        let mut arrivals: Vec<PathBuf> = self.next_moves(redo).into_iter().map(|(_, to)| to).collect();
        if !redo {
            if let Some(r) = self.inner.undo.lock().last() {
                r.entry.trashed(&mut arrivals);
            }
        }
        arrivals
    }

    pub fn peek_undo_label(&self) -> Option<&'static str> {
        self.inner.undo.lock().last().map(|r| r.entry.label())
    }

    pub fn peek_redo_label(&self) -> Option<&'static str> {
        self.inner.redo.lock().last().map(|r| r.entry.label())
    }

    /// Reverses the most recent operation. Returns its label and the folders it touched.
    pub async fn undo(&self) -> Result<Option<(&'static str, Vec<PathBuf>)>> {
        self.step(true).await
    }

    /// Re-applies the most recently undone operation.
    pub async fn redo(&self) -> Result<Option<(&'static str, Vec<PathBuf>)>> {
        self.step(false).await
    }

    async fn step(&self, undoing: bool) -> Result<Option<(&'static str, Vec<PathBuf>)>> {
        let st = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _busy = st.busy.lock();
            let (source, target) = if undoing { (&st.undo, &st.redo) } else { (&st.redo, &st.undo) };
            let Some(rec) = source.lock().pop() else {
                return Ok(None);
            };
            let label = rec.entry.label();
            let mut dirty = Vec::new();
            rec.entry.touched(&mut dirty);
            dirty.sort();
            dirty.dedup();

            let at = rec.at;
            let applied = if undoing { revert(rec.entry, at) } else { reapply(rec.entry) };
            if let Some(entry) = applied.done.filter(|e| !e.is_empty()) {
                target.lock().push(Recorded { entry, at: now() });
            }
            if let Some(entry) = applied.left.filter(|e| !e.is_empty()) {
                source.lock().push(Recorded { entry, at });
            }
            match applied.error {
                Some(e) => Err(e),
                None => Ok(Some((label, dirty))),
            }
        })
        .await
        .map_err(|e| ThunderError::Op(e.to_string()))?
    }
}

/// What an undo/redo step managed to do: the part to put on the opposite stack, the part that is
/// still pending because of an error, and that error.
struct Applied {
    done: Option<UndoEntry>,
    left: Option<UndoEntry>,
    error: Option<ThunderError>,
}

impl Applied {
    fn whole(entry: UndoEntry, res: Result<()>) -> Self {
        match res {
            Ok(()) => Self { done: Some(entry), left: None, error: None },
            Err(e) => Self { done: None, left: Some(entry), error: Some(e) },
        }
    }

    fn split(done: UndoEntry, left: UndoEntry, error: Option<ThunderError>) -> Self {
        Self { done: Some(done), left: Some(left), error }
    }
}

/// Applies `f` to every item and sorts them into finished and failed ones.
fn each<T: Clone>(
    items: Vec<T>,
    mut f: impl FnMut(&T) -> Result<T>,
) -> (Vec<T>, Vec<T>, Option<ThunderError>) {
    let (mut done, mut left, mut err) = (Vec::new(), Vec::new(), None);
    for it in items {
        match f(&it) {
            Ok(n) => done.push(n),
            Err(e) => {
                left.push(it);
                err = err.or(Some(e));
            }
        }
    }
    (done, left, err)
}

fn revert(entry: UndoEntry, at: (i64, i64)) -> Applied {
    match entry {
        UndoEntry::Rename { ref from, ref to } => {
            let r = rename_entry(to, from);
            Applied::whole(entry, r)
        }
        UndoEntry::BulkRename { ref pairs } => {
            let back: Vec<_> = pairs.iter().map(|(o, n)| (n.clone(), o.clone())).collect();
            let r = rename_pairs(&back);
            Applied::whole(entry, r)
        }
        UndoEntry::Mkdir { ref path } => {
            let r = std::fs::remove_dir(path).map_err(|e| match e.raw_os_error() {
                Some(libc::ENOTEMPTY | libc::EEXIST) => ThunderError::Op(format!(
                    "{} is no longer empty and was kept",
                    path.display()
                )),
                _ => ThunderError::from_io(path, e),
            });
            Applied::whole(entry, r)
        }
        UndoEntry::Trash { items, trash_root } => {
            let (done, left, err) = each(items, |(orig, name)| {
                restore_sync(&trash_root, name.as_ref()).map(|_| (orig.clone(), name.clone()))
            });
            Applied::split(
                UndoEntry::Trash { items: done, trash_root: trash_root.clone() },
                UndoEntry::Trash { items: left, trash_root },
                err,
            )
        }
        UndoEntry::Move { mut pairs } => {
            pairs.reverse();
            let (mut done, mut left, err) = each(pairs, |(orig, moved)| {
                if let Some(p) = orig.parent() {
                    std::fs::create_dir_all(p).map_err(|e| ThunderError::from_io(p, e))?;
                }
                move_merge(moved, orig).map(|()| (orig.clone(), moved.clone()))
            });
            done.reverse();
            left.reverse();
            Applied::split(UndoEntry::Move { pairs: done }, UndoEntry::Move { pairs: left }, err)
        }
        UndoEntry::Copy { mut pairs } => {
            pairs.reverse();
            let (mut done, mut left, err) =
                each(pairs, |(src, copy)| remove_created(copy, at).map(|()| (src.clone(), copy.clone())));
            done.reverse();
            left.reverse();
            Applied::split(UndoEntry::Copy { pairs: done }, UndoEntry::Copy { pairs: left }, err)
        }
        UndoEntry::Link { links } => {
            let (done, left, err) = each(links, |(target, link)| {
                match std::fs::read_link(link) {
                    Ok(t) if t == *target => {
                        std::fs::remove_file(link).map_err(|e| ThunderError::from_io(link, e))?
                    }
                    Ok(_) => return Err(changed(link)),
                    Err(e) => return Err(ThunderError::from_io(link, e)),
                }
                Ok((target.clone(), link.clone()))
            });
            Applied::split(UndoEntry::Link { links: done }, UndoEntry::Link { links: left }, err)
        }
        UndoEntry::Create { label, paths } => {
            let (_, left, error) = each(paths, |p| remove_created(p, at).map(|()| p.clone()));
            // The data came from somewhere else, so there is nothing to redo from.
            Applied { done: None, left: Some(UndoEntry::Create { label, paths: left }), error }
        }
        UndoEntry::Group(mut v) => {
            v.reverse();
            let mut a = group(v, |e| revert(e, at));
            for part in [&mut a.done, &mut a.left].into_iter().flatten() {
                if let UndoEntry::Group(v) = part {
                    v.reverse();
                }
            }
            a
        }
    }
}

fn reapply(entry: UndoEntry) -> Applied {
    match entry {
        UndoEntry::Rename { ref from, ref to } => {
            let r = rename_entry(from, to);
            Applied::whole(entry, r)
        }
        UndoEntry::BulkRename { ref pairs } => {
            let r = rename_pairs(pairs);
            Applied::whole(entry, r)
        }
        UndoEntry::Mkdir { ref path } => {
            let r = std::fs::create_dir(path).map_err(|e| ThunderError::from_io(path, e));
            Applied::whole(entry, r)
        }
        UndoEntry::Trash { items, trash_root } => {
            let (done, left, err) = each(items, |(orig, _)| {
                move_to_trash_sync(orig, &trash_root).map(|it| (orig.clone(), it.trash_name))
            });
            Applied::split(
                UndoEntry::Trash { items: done, trash_root: trash_root.clone() },
                UndoEntry::Trash { items: left, trash_root },
                err,
            )
        }
        UndoEntry::Move { pairs } => {
            let (done, left, err) = each(pairs, |(orig, moved)| {
                move_merge(orig, moved).map(|()| (orig.clone(), moved.clone()))
            });
            Applied::split(UndoEntry::Move { pairs: done }, UndoEntry::Move { pairs: left }, err)
        }
        UndoEntry::Copy { pairs } => {
            let (done, left, err) = each(pairs, |(src, copy)| {
                copy_tree(src, copy).map(|()| (src.clone(), copy.clone()))
            });
            Applied::split(UndoEntry::Copy { pairs: done }, UndoEntry::Copy { pairs: left }, err)
        }
        UndoEntry::Link { links } => {
            let (done, left, err) = each(links, |(target, link)| {
                std::os::unix::fs::symlink(target, link)
                    .map_err(|e| ThunderError::from_io(link, e))
                    .map(|()| (target.clone(), link.clone()))
            });
            Applied::split(UndoEntry::Link { links: done }, UndoEntry::Link { links: left }, err)
        }
        UndoEntry::Create { .. } => Applied { done: None, left: None, error: None },
        UndoEntry::Group(v) => group(v, reapply),
    }
}

fn group(v: Vec<UndoEntry>, mut f: impl FnMut(UndoEntry) -> Applied) -> Applied {
    let (mut done, mut left, mut error) = (Vec::new(), Vec::new(), None);
    for e in v {
        let a = f(e);
        done.extend(a.done.filter(|e| !e.is_empty()));
        left.extend(a.left.filter(|e| !e.is_empty()));
        error = error.or(a.error);
    }
    Applied { done: Some(UndoEntry::Group(done)), left: Some(UndoEntry::Group(left)), error }
}

fn changed(p: &Path) -> ThunderError {
    ThunderError::Op(format!("{} was changed afterwards and was kept", p.display()))
}

/// Deletes something an operation created, unless it or anything in it was touched since.
/// The inode change time is used because programs cannot set it.
fn remove_created(path: &Path, at: (i64, i64)) -> Result<()> {
    if !exists(path) {
        return Ok(());
    }
    for e in walk(path) {
        let e = e.map_err(|e| ThunderError::Op(e.to_string()))?;
        let m = e.metadata().map_err(|e| ThunderError::Op(e.to_string()))?;
        if (m.ctime(), m.ctime_nsec()) > at {
            return Err(changed(e.path()));
        }
    }
    remove_tree(path, &mut |_| true)
}

// src/fs/ops.rs — Background file operations: copy, move, trash, delete, link, rename, archives.
// Each job runs on its own blocking thread, can be paused and cancelled at any point, asks about
// conflicts and errors through `OpsEvent`, and records exactly what it did for undo.
use std::collections::HashMap;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::{Condvar, Mutex};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::error::{Result, ThunderError};
use crate::fs::history::{UndoEntry, UndoHistory};
use crate::fs::util::{
    self, copy_metadata, copy_regular, copy_special, create_private_dir, exists, io_for_rename,
    is_same_or_inside, list_names, rename_entry, rename_noreplace, resolve_parent, temp_sibling,
    unique_copy_path, unique_path,
};
use crate::fs::{archive, format_bytes, renamer, trash};

#[derive(Debug, Clone)]
pub enum FileOpKind {
    Copy {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    Move {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    /// Creates a symlink to each source in `dest_dir`.
    Link {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    /// Copies each source next to itself.
    Duplicate {
        sources: Vec<PathBuf>,
    },
    Trash {
        targets: Vec<PathBuf>,
        /// Home trash; items on other volumes use the trash of their own volume.
        trash_root: PathBuf,
    },
    /// Deletes permanently.
    Delete {
        targets: Vec<PathBuf>,
    },
    /// Puts items from a trash's `files` folder back where they came from.
    Restore {
        items: Vec<PathBuf>,
    },
    EmptyTrash {
        roots: Vec<PathBuf>,
    },
    Mkdir {
        path: PathBuf,
    },
    /// Creates an empty file, or a copy of `template`.
    CreateFile {
        path: PathBuf,
        template: Option<PathBuf>,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    BulkRename {
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    /// Unpacks each archive into `dest_dir` without replacing anything there.
    Extract {
        archives: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    /// Unpacks single entries, given by their path inside the archive.
    ExtractMembers {
        archive: PathBuf,
        members: Vec<String>,
        dest_dir: PathBuf,
        /// For opening or copying files out of an archive; not something to undo.
        temporary: bool,
    },
    Compress {
        sources: Vec<PathBuf>,
        archive: PathBuf,
    },
}

impl FileOpKind {
    pub fn title(&self) -> &'static str {
        match self {
            FileOpKind::Copy { .. } => "Copy",
            FileOpKind::Move { .. } => "Move",
            FileOpKind::Link { .. } => "Create Link",
            FileOpKind::Duplicate { .. } => "Duplicate",
            FileOpKind::Trash { .. } => "Move to Trash",
            FileOpKind::Delete { .. } => "Delete",
            FileOpKind::Restore { .. } => "Restore",
            FileOpKind::EmptyTrash { .. } => "Empty Trash",
            FileOpKind::Mkdir { .. } => "Create Folder",
            FileOpKind::CreateFile { .. } => "Create File",
            FileOpKind::Rename { .. } => "Rename",
            FileOpKind::BulkRename { .. } => "Bulk Rename",
            FileOpKind::Extract { .. } | FileOpKind::ExtractMembers { .. } => "Extract",
            FileOpKind::Compress { .. } => "Compress",
        }
    }

    fn past_tense(&self) -> &'static str {
        match self {
            FileOpKind::Copy { .. } => "Copied",
            FileOpKind::Move { .. } => "Moved",
            FileOpKind::Link { .. } => "Linked",
            FileOpKind::Duplicate { .. } => "Duplicated",
            FileOpKind::Trash { .. } => "Moved to trash:",
            FileOpKind::Delete { .. } | FileOpKind::EmptyTrash { .. } => "Permanently deleted",
            FileOpKind::Restore { .. } => "Restored",
            FileOpKind::Mkdir { .. } | FileOpKind::CreateFile { .. } => "Created",
            FileOpKind::Rename { .. } | FileOpKind::BulkRename { .. } => "Renamed",
            FileOpKind::Extract { .. } | FileOpKind::ExtractMembers { .. } => "Extracted",
            FileOpKind::Compress { .. } => "Compressed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Pending,
    Running,
    Paused,
    /// Waiting for the user to answer a conflict or error prompt.
    WaitingConflict,
    Completed,
    Cancelled,
    Failed,
}

impl JobStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, JobStatus::Completed | JobStatus::Cancelled | JobStatus::Failed)
    }
}

#[derive(Debug, Clone)]
pub struct JobProgress {
    pub job_id: u64,
    pub label: String,
    pub status: JobStatus,
    pub current_item: String,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub bytes_per_sec: f64,
    pub eta_seconds: Option<f64>,
    /// Why the job failed, or what a completed job could not do.
    pub error: Option<String>,
    /// One sentence for the user, set once the job has finished.
    pub summary: String,
    /// Top-level paths the job produced, set once it has finished.
    pub results: Vec<PathBuf>,
    /// The finished job can be undone, at least in part.
    pub undoable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    /// Replace files. Folders are merged and the files inside them replaced.
    Overwrite,
    Skip,
    /// Keep both by giving the new item a different name.
    Rename,
    /// Combine folders, asking again for files that exist in both.
    Merge,
}

#[derive(Debug, Clone, Copy)]
pub struct ConflictDecision {
    pub action: ConflictAction,
    pub apply_to_all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorAction {
    Retry,
    Skip,
}

#[derive(Debug, Clone, Copy)]
pub struct ErrorDecision {
    pub action: ErrorAction,
    pub apply_to_all: bool,
}

/// Answers a waiting job. Clones share one answer; dropping them all cancels the job.
#[derive(Debug)]
pub struct Responder<T>(Arc<Mutex<Option<oneshot::Sender<T>>>>);

impl<T> Clone for Responder<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Responder<T> {
    fn new() -> (Self, oneshot::Receiver<T>) {
        let (tx, rx) = oneshot::channel();
        (Self(Arc::new(Mutex::new(Some(tx)))), rx)
    }

    /// Takes the right to answer. Every window receives the request; the first one shows it.
    pub fn claim(&self) -> Option<Responder<T>> {
        let tx = self.0.lock().take()?;
        Some(Self(Arc::new(Mutex::new(Some(tx)))))
    }

    pub fn send(&self, answer: T) {
        if let Some(tx) = self.0.lock().take() {
            let _ = tx.send(answer);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ItemInfo {
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_ts: i64,
}

impl From<&Metadata> for ItemInfo {
    fn from(m: &Metadata) -> Self {
        Self { is_dir: m.is_dir(), size_bytes: m.len(), modified_ts: m.mtime() }
    }
}

#[derive(Debug, Clone)]
pub struct ConflictRequest {
    pub job_id: u64,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_info: ItemInfo,
    pub dst_info: ItemInfo,
    pub responder: Responder<ConflictDecision>,
}

#[derive(Debug, Clone)]
pub struct ErrorRequest {
    pub job_id: u64,
    pub label: String,
    pub path: PathBuf,
    pub message: String,
    pub responder: Responder<ErrorDecision>,
}

#[derive(Debug, Clone)]
pub enum OpsEvent {
    Progress(JobProgress),
    Conflict(ConflictRequest),
    Error(ErrorRequest),
    DirDirty(PathBuf),
}

/// Delivers every event to every open window.
#[derive(Default)]
struct EventHub {
    subs: Mutex<Vec<async_channel::Sender<OpsEvent>>>,
}

impl EventHub {
    /// Returns false when nobody is listening.
    fn send(&self, evt: OpsEvent) -> bool {
        let mut subs = self.subs.lock();
        subs.retain(|tx| tx.try_send(evt.clone()).is_ok());
        !subs.is_empty()
    }
}

#[derive(Default)]
struct ControlState {
    paused: bool,
    cancelled: bool,
}

#[derive(Clone, Default)]
pub struct JobControl {
    state: Arc<(Mutex<ControlState>, Condvar)>,
    /// Mirror of `cancelled` that can be polled cheaply.
    stop: Arc<AtomicBool>,
}

impl JobControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_paused(&self, pause: bool) {
        self.state.0.lock().paused = pause;
        self.state.1.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        self.state.0.lock().paused
    }

    pub fn cancel(&self) {
        let mut s = self.state.0.lock();
        s.cancelled = true;
        s.paused = false;
        self.stop.store(true, Ordering::Relaxed);
        self.state.1.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn wait_while_paused(&self) {
        let mut s = self.state.0.lock();
        while s.paused && !s.cancelled {
            self.state.1.wait(&mut s);
        }
    }
}

pub struct FileOpsManager {
    handle: Handle,
    next_id: AtomicU64,
    controls: Arc<Mutex<HashMap<u64, JobControl>>>,
    hub: Arc<EventHub>,
    pub history: Arc<UndoHistory>,
}

impl FileOpsManager {
    pub fn new(handle: Handle) -> Self {
        Self {
            handle,
            next_id: AtomicU64::new(1),
            controls: Arc::default(),
            hub: Arc::default(),
            history: Arc::new(UndoHistory::new()),
        }
    }

    /// Each receiver gets every event from now on; dropping it unsubscribes.
    pub fn subscribe(&self) -> async_channel::Receiver<OpsEvent> {
        let (tx, rx) = async_channel::unbounded();
        self.hub.subs.lock().push(tx);
        rx
    }

    fn control(&self, job_id: u64) -> Option<JobControl> {
        self.controls.lock().get(&job_id).cloned()
    }

    pub fn pause_job(&self, job_id: u64) {
        if let Some(c) = self.control(job_id) {
            c.set_paused(true);
        }
    }

    pub fn resume_job(&self, job_id: u64) {
        if let Some(c) = self.control(job_id) {
            c.set_paused(false);
        }
    }

    pub fn toggle_pause(&self, job_id: u64) -> Option<bool> {
        let c = self.control(job_id)?;
        let next = !c.is_paused();
        c.set_paused(next);
        Some(next)
    }

    pub fn cancel_job(&self, job_id: u64) {
        if let Some(c) = self.control(job_id) {
            c.cancel();
        }
    }

    pub fn cancel_all(&self) {
        for c in self.controls.lock().values() {
            c.cancel();
        }
    }

    /// Number of jobs that have not finished yet.
    pub fn active_jobs(&self) -> usize {
        self.controls.lock().len()
    }

    /// Starts an operation that asks the user about conflicts and errors. Returns its job id.
    pub fn submit(&self, op: FileOpKind) -> u64 {
        self.start(op, None)
    }

    /// Like `submit`; with a policy every conflict is answered by it and nothing is ever asked.
    pub fn submit_with_policy(&self, op: FileOpKind, policy: Option<ConflictAction>) -> u64 {
        self.start(op, policy)
    }

    fn start(&self, op: FileOpKind, policy: Option<ConflictAction>) -> u64 {
        let job_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ctl = JobControl::new();
        self.controls.lock().insert(job_id, ctl.clone());
        let controls = self.controls.clone();
        let job = Job::new(job_id, &op, ctl, self.hub.clone(), policy);
        let history = self.history.clone();
        self.handle.spawn_blocking(move || {
            let last = job.run(op, &history);
            controls.lock().remove(&job_id);
            last();
        });
        job_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Everything arrived at the destination.
    Done,
    /// Something was skipped, so the source must stay.
    Kept,
}

struct Transfer {
    src: PathBuf,
    dst: PathBuf,
    /// The bytes were copied, so the source still exists until the item is finished.
    copied: bool,
}

/// A source to delete once its whole top-level item has been copied to another disk.
struct Leftover {
    path: PathBuf,
    is_dir: bool,
    stamp: (i64, i64, u64),
}

fn stamp(m: &Metadata) -> (i64, i64, u64) {
    (m.mtime(), m.mtime_nsec(), m.len())
}

struct Job {
    id: u64,
    label: String,
    ctl: JobControl,
    hub: Arc<EventHub>,

    files_done: usize,
    files_total: usize,
    bytes_done: u64,
    bytes_total: u64,
    current: String,
    last_emit: Instant,
    last_bytes: u64,
    speed: f64,

    interactive: bool,
    file_policy: Option<ConflictAction>,
    dir_policy: Option<ConflictAction>,
    skip_errors: bool,

    moving: bool,
    /// Totals were measured per file rather than counted per item.
    measured: bool,
    transfers: Vec<Transfer>,
    leftovers: Vec<Leftover>,

    undo: Vec<UndoEntry>,
    results: Vec<PathBuf>,
    dirty: Vec<PathBuf>,
    completed_items: usize,
    skipped: usize,
    /// Files that had to make place for new ones and are gone.
    replaced: usize,
    warning: Option<String>,
}

impl Job {
    fn new(
        id: u64,
        op: &FileOpKind,
        ctl: JobControl,
        hub: Arc<EventHub>,
        policy: Option<ConflictAction>,
    ) -> Self {
        Self {
            id,
            label: op.title().to_string(),
            ctl,
            hub,
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            current: String::new(),
            last_emit: Instant::now(),
            last_bytes: 0,
            speed: 0.0,
            interactive: policy.is_none(),
            file_policy: policy,
            dir_policy: policy,
            skip_errors: false,
            moving: false,
            measured: false,
            transfers: Vec::new(),
            leftovers: Vec::new(),
            undo: Vec::new(),
            results: Vec::new(),
            dirty: Vec::new(),
            completed_items: 0,
            skipped: 0,
            replaced: 0,
            warning: None,
        }
    }

    /// Does the work and returns a closure that announces the result, so the job is already
    /// gone from the active list when listeners hear that it finished.
    fn run(mut self, op: FileOpKind, history: &UndoHistory) -> impl FnOnce() {
        self.emit(JobStatus::Running, true);
        let verb = op.past_tense();
        let res = self.perform(op);
        self.flush_transfers();
        let undoable = history.push_all(std::mem::take(&mut self.undo));

        self.dirty.sort();
        self.dirty.dedup();
        for d in std::mem::take(&mut self.dirty) {
            self.hub.send(OpsEvent::DirDirty(d));
        }

        let status = match &res {
            Ok(()) => JobStatus::Completed,
            Err(ThunderError::Cancelled) => JobStatus::Cancelled,
            Err(_) => JobStatus::Failed,
        };
        let mut p = self.progress(status);
        p.eta_seconds = None;
        p.undoable = undoable;
        p.error = match res {
            Err(ThunderError::Cancelled) => None,
            Err(e) => Some(e.to_string()),
            Ok(()) => self.warning.take(),
        };
        p.summary = match status {
            JobStatus::Completed => {
                p.files_done = p.files_total;
                p.bytes_done = p.bytes_total;
                let what = match self.results.as_slice() {
                    [one] => format!("“{}”", display_name(one)),
                    _ => count_items(self.completed_items),
                };
                let mut text = match (self.completed_items, self.skipped) {
                    (0, 0) => "Nothing to do".into(),
                    (0, n) => format!("Skipped {}", count_items(n)),
                    (_, 0) => format!("{verb} {what}"),
                    (_, n) => format!("{verb} {what}, skipped {n}"),
                };
                match self.replaced {
                    0 => {}
                    1 => text.push_str(", replaced 1 file"),
                    n => text.push_str(&format!(", replaced {n} files")),
                }
                text
            }
            JobStatus::Cancelled => format!("{} cancelled", self.label),
            _ => format!("{} failed: {}", self.label, p.error.as_deref().unwrap_or("unknown error")),
        };
        p.results = std::mem::take(&mut self.results);
        let hub = self.hub.clone();
        move || {
            hub.send(OpsEvent::Progress(p));
        }
    }

    // --- progress, pausing and prompts -------------------------------------------------------

    fn progress(&self, status: JobStatus) -> JobProgress {
        let left = self.bytes_total.saturating_sub(self.bytes_done) as f64;
        JobProgress {
            job_id: self.id,
            label: self.label.clone(),
            status,
            current_item: self.current.clone(),
            files_done: self.files_done.min(self.files_total),
            files_total: self.files_total,
            bytes_done: self.bytes_done.min(self.bytes_total),
            bytes_total: self.bytes_total,
            bytes_per_sec: self.speed,
            eta_seconds: (self.speed > 1.0 && left > 0.0).then(|| left / self.speed),
            error: None,
            summary: String::new(),
            results: Vec::new(),
            undoable: false,
        }
    }

    fn emit(&mut self, status: JobStatus, force: bool) {
        let elapsed = self.last_emit.elapsed().as_secs_f64();
        if !force && elapsed < 0.1 {
            return;
        }
        if elapsed >= 0.05 {
            let now = self.bytes_done.saturating_sub(self.last_bytes) as f64 / elapsed;
            // Smoothed so the remaining time does not jump around.
            self.speed = if self.speed <= 0.0 { now } else { self.speed * 0.8 + now * 0.2 };
            self.last_bytes = self.bytes_done;
            self.last_emit = Instant::now();
        }
        self.hub.send(OpsEvent::Progress(self.progress(status)));
    }

    /// Blocks while paused; fails once cancelled.
    fn checkpoint(&mut self) -> Result<()> {
        if self.ctl.is_paused() {
            self.emit(JobStatus::Paused, true);
            self.ctl.wait_while_paused();
            self.last_emit = Instant::now();
            self.last_bytes = self.bytes_done;
            self.emit(JobStatus::Running, true);
        }
        if self.ctl.is_cancelled() {
            return Err(ThunderError::Cancelled);
        }
        Ok(())
    }

    fn begin(&mut self, item: &Path) -> Result<()> {
        self.checkpoint()?;
        self.current = display_name(item);
        self.emit(JobStatus::Running, false);
        Ok(())
    }

    fn wait_answer<T>(&mut self, rx: oneshot::Receiver<T>) -> Result<T> {
        let answer = rx.blocking_recv().map_err(|_| ThunderError::Cancelled);
        self.last_emit = Instant::now();
        self.last_bytes = self.bytes_done;
        self.checkpoint()?;
        answer
    }

    fn resolve_conflict(
        &mut self,
        src: &Path,
        sm: &Metadata,
        dst: &Path,
        dm: &Metadata,
    ) -> Result<ConflictAction> {
        let both_dirs = sm.is_dir() && dm.is_dir();
        let policy = if both_dirs { self.dir_policy } else { self.file_policy };
        if let Some(p) = policy {
            return Ok(p);
        }
        self.emit(JobStatus::WaitingConflict, true);
        let (responder, rx) = Responder::new();
        let heard = self.hub.send(OpsEvent::Conflict(ConflictRequest {
            job_id: self.id,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            src_info: sm.into(),
            dst_info: dm.into(),
            responder,
        }));
        if !heard {
            return Ok(ConflictAction::Skip);
        }
        let d = self.wait_answer(rx)?;
        if d.apply_to_all {
            self.dir_policy = Some(d.action);
            // Merging says nothing about the files inside; those are still asked about.
            if d.action != ConflictAction::Merge {
                self.file_policy = Some(d.action);
            }
        }
        Ok(d.action)
    }

    /// Decides whether to try again (true) or leave the item out (false).
    fn ask_retry(&mut self, path: &Path, err: ThunderError) -> Result<bool> {
        if matches!(err, ThunderError::Cancelled) {
            return Err(err);
        }
        if self.skip_errors {
            return Ok(false);
        }
        if !self.interactive || self.files_total <= 1 {
            return Err(err);
        }
        self.emit(JobStatus::WaitingConflict, true);
        let (responder, rx) = Responder::new();
        let heard = self.hub.send(OpsEvent::Error(ErrorRequest {
            job_id: self.id,
            label: self.label.clone(),
            path: path.to_path_buf(),
            message: err.to_string(),
            responder,
        }));
        if !heard {
            return Err(err);
        }
        let d = self.wait_answer(rx)?;
        if d.action == ErrorAction::Skip && d.apply_to_all {
            self.skip_errors = true;
        }
        Ok(d.action == ErrorAction::Retry)
    }

    /// Runs `f` for one item, offering retry and skip when it fails. `None` means skipped.
    fn guarded<T>(&mut self, path: &Path, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<Option<T>> {
        loop {
            let bytes = self.bytes_done;
            match f(self) {
                Ok(v) => return Ok(Some(v)),
                Err(e) => {
                    self.bytes_done = bytes;
                    if !self.ask_retry(path, e)? {
                        self.skipped += 1;
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn touch_parent(&mut self, p: &Path) {
        self.dirty.extend(p.parent().map(Path::to_path_buf));
    }

    /// Counts an item as finished without having copied its bytes.
    fn credit(&mut self, now_at: &Path) {
        let (files, bytes) = if self.measured {
            util::measure(now_at, &|| true)
        } else {
            (1, 0)
        };
        self.files_done += files;
        self.bytes_done += bytes;
        self.last_bytes += bytes;
    }

    // --- operations --------------------------------------------------------------------------

    fn perform(&mut self, op: FileOpKind) -> Result<()> {
        match op {
            FileOpKind::Copy { sources, dest_dir } => self.transfer_all(&sources, &dest_dir),
            FileOpKind::Move { sources, dest_dir } => {
                self.moving = true;
                self.transfer_all(&sources, &dest_dir)
            }
            FileOpKind::Duplicate { sources } => {
                self.measure_all(&sources);
                for src in &sources {
                    let dir = src.parent().unwrap_or(Path::new("/")).to_path_buf();
                    self.transfer_item(src, &dir)?;
                }
                Ok(())
            }
            FileOpKind::Link { sources, dest_dir } => self.link(&sources, &dest_dir),
            FileOpKind::Trash { targets, trash_root } => self.trash(&targets, &trash_root),
            FileOpKind::Delete { targets } => self.delete(&targets),
            FileOpKind::Restore { items } => self.restore(&items),
            FileOpKind::EmptyTrash { roots } => self.empty_trash(&roots),
            FileOpKind::Mkdir { path } => {
                self.files_total = 1;
                self.begin(&path)?;
                std::fs::create_dir(&path).map_err(|e| ThunderError::from_io(&path, e))?;
                self.undo.push(UndoEntry::Mkdir { path: path.clone() });
                self.produced(path);
                Ok(())
            }
            FileOpKind::CreateFile { path, template } => {
                self.files_total = 1;
                self.begin(&path)?;
                match template {
                    Some(t) => copy_regular(&t, &path, false, &mut |_| true)?,
                    None => {
                        std::fs::File::create_new(&path)
                            .map_err(|e| ThunderError::from_io(&path, e))?;
                    }
                }
                self.undo.push(UndoEntry::Create { label: "Create File", paths: vec![path.clone()] });
                self.produced(path);
                Ok(())
            }
            FileOpKind::Rename { from, to } => self.rename(&from, to),
            FileOpKind::BulkRename { pairs } => {
                self.files_total = pairs.len();
                self.checkpoint()?;
                renamer::rename_pairs(&pairs)?;
                for (from, to) in &pairs {
                    self.touch_parent(from);
                    self.produced(to.clone());
                }
                self.undo.push(UndoEntry::BulkRename { pairs });
                Ok(())
            }
            FileOpKind::Extract { archives, dest_dir } => self.extract(&archives, &dest_dir),
            FileOpKind::ExtractMembers { archive, members, dest_dir, temporary } => {
                self.files_total = 1;
                self.bytes_total = archive::archive_len(&archive);
                self.begin(&archive)?;
                let made = archive::extract_members(&archive, &members, &dest_dir, &mut |name, n| {
                    self.tick(name, n)
                })?;
                self.dirty.push(dest_dir);
                self.completed_items = made.len();
                self.results.clone_from(&made);
                if !temporary {
                    self.undo.push(UndoEntry::Create { label: "Extract", paths: made });
                }
                Ok(())
            }
            FileOpKind::Compress { sources, archive } => self.compress(&sources, &archive),
        }
    }

    /// Notes one finished top-level result.
    fn produced(&mut self, path: PathBuf) {
        self.files_done += 1;
        self.completed_items += 1;
        self.touch_parent(&path);
        self.results.push(path);
    }

    fn rename(&mut self, from: &Path, mut to: PathBuf) -> Result<()> {
        self.files_total = 1;
        self.begin(from)?;
        if from == to {
            return Ok(());
        }
        match rename_entry(from, &to) {
            Err(ThunderError::AlreadyExists(_)) => {
                let fail = |p: &Path, e| ThunderError::from_io(p, e);
                let sm = std::fs::symlink_metadata(from).map_err(|e| fail(from, e))?;
                let dm = std::fs::symlink_metadata(&to).map_err(|e| fail(&to, e))?;
                match self.resolve_conflict(from, &sm, &to, &dm)? {
                    ConflictAction::Skip => {
                        self.skipped += 1;
                        return Ok(());
                    }
                    ConflictAction::Rename => {
                        to = unique_copy_path(&to, sm.is_dir());
                        rename_entry(from, &to)?;
                    }
                    ConflictAction::Overwrite | ConflictAction::Merge if dm.is_dir() => {
                        return Err(ThunderError::Op(format!(
                            "A folder named “{}” already exists",
                            display_name(&to)
                        )));
                    }
                    ConflictAction::Overwrite | ConflictAction::Merge if sm.is_dir() => {
                        return Err(ThunderError::AlreadyExists(to));
                    }
                    ConflictAction::Overwrite | ConflictAction::Merge => {
                        std::fs::rename(from, &to).map_err(|e| io_for_rename(from, &to, e))?;
                    }
                }
            }
            r => r?,
        }
        self.undo.push(UndoEntry::Rename { from: from.to_path_buf(), to: to.clone() });
        self.touch_parent(from);
        self.produced(to);
        Ok(())
    }

    fn link(&mut self, sources: &[PathBuf], dest_dir: &Path) -> Result<()> {
        self.files_total = sources.len();
        let mut links = Vec::new();
        for src in sources {
            self.begin(src)?;
            let name = file_name(src)?;
            let same_dir = resolve_parent(&dest_dir.join(name)) == resolve_parent(src);
            let link = if same_dir {
                let mut n = std::ffi::OsString::from("Link to ");
                n.push(name);
                dest_dir.join(n)
            } else {
                dest_dir.join(name)
            };
            let link = unique_path(&link, src.is_dir());
            let made = self.guarded(src, |_| {
                std::os::unix::fs::symlink(src, &link).map_err(|e| ThunderError::from_io(&link, e))
            })?;
            if made.is_some() {
                links.push((src.clone(), link.clone()));
                self.produced(link);
            }
        }
        self.undo.push(UndoEntry::Link { links });
        Ok(())
    }

    fn trash(&mut self, targets: &[PathBuf], home: &Path) -> Result<()> {
        self.files_total = targets.len();
        let mut by_root: Vec<(PathBuf, Vec<(PathBuf, String)>)> = Vec::new();
        let mut run = || -> Result<()> {
            for t in targets {
                self.begin(t)?;
                let root = trash::trash_root_for(t, home);
                let item = self.guarded(t, |_| trash::move_to_trash_sync(t, &root))?;
                self.files_done += 1;
                self.touch_parent(t);
                let Some(item) = item else { continue };
                self.completed_items += 1;
                self.dirty.push(root.join("files"));
                let rec = (item.original_path, item.trash_name);
                match by_root.iter_mut().find(|(r, _)| *r == root) {
                    Some((_, v)) => v.push(rec),
                    None => by_root.push((root, vec![rec])),
                }
            }
            Ok(())
        };
        let res = run();
        self.undo.extend(
            by_root
                .into_iter()
                .map(|(trash_root, items)| UndoEntry::Trash { items, trash_root }),
        );
        res
    }

    /// Deletes one tree, counting each file as it goes.
    fn delete_tree(&mut self, path: &Path) -> Result<()> {
        let mut step = |p: &Path| {
            let ok = self.begin(p).is_ok();
            self.files_done += 1;
            ok
        };
        match trash::split_trash_path(path) {
            Some((root, name)) => trash::purge_sync(&root, &name, &mut step),
            None => util::remove_tree(path, &mut step),
        }
    }

    fn delete(&mut self, targets: &[PathBuf]) -> Result<()> {
        for t in targets {
            if self.ctl.is_cancelled() {
                break;
            }
            self.files_total += crate::fs::util::walk(t).into_iter().flatten().count();
        }
        for t in targets {
            self.touch_parent(t);
            let before = self.files_done;
            let done = self.guarded(t, |j| {
                j.files_done = before;
                j.delete_tree(t)
            })?;
            if done.is_some() {
                self.completed_items += 1;
            }
        }
        Ok(())
    }

    fn restore(&mut self, items: &[PathBuf]) -> Result<()> {
        self.files_total = items.len();
        for it in items {
            self.begin(it)?;
            let back = self.guarded(it, |_| match trash::split_trash_path(it) {
                Some((root, name)) => trash::restore_sync(&root, &name),
                None => Err(ThunderError::Op(format!("{} is not in the trash", it.display()))),
            })?;
            self.touch_parent(it);
            match back {
                Some(p) => self.produced(p),
                None => self.files_done += 1,
            }
        }
        Ok(())
    }

    fn empty_trash(&mut self, roots: &[PathBuf]) -> Result<()> {
        for r in roots {
            self.files_total += crate::fs::util::walk(&r.join("files")).min_depth(1).into_iter().count();
        }
        let mut first_err = None;
        for r in roots {
            self.dirty.push(r.join("files"));
            let res = trash::empty_trash_sync(r, &mut |p| {
                let ok = self.begin(p).is_ok();
                self.files_done += 1;
                ok
            });
            match res {
                Ok(n) => self.completed_items += n,
                Err(ThunderError::Cancelled) => return Err(ThunderError::Cancelled),
                Err(e) => first_err = first_err.or(Some(e)),
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    fn extract(&mut self, archives: &[PathBuf], dest_dir: &Path) -> Result<()> {
        self.files_total = archives.len();
        self.bytes_total = archives.iter().map(|a| archive::archive_len(a)).sum();
        self.dirty.push(dest_dir.to_path_buf());
        let mut made = Vec::new();
        let mut res = Ok(());
        for a in archives {
            let before = self.bytes_done;
            let out = self.begin(a).and_then(|_| {
                self.guarded(a, |j| {
                    archive::extract_to_new(a, dest_dir, &mut |name, n| j.tick(name, n))
                })
            });
            // Decoders may read some parts twice or skip the end.
            self.bytes_done = before + archive::archive_len(a);
            self.files_done += 1;
            match out {
                Ok(Some(p)) => {
                    self.completed_items += 1;
                    self.results.push(p.clone());
                    made.push(p);
                }
                Ok(None) => {}
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        self.undo.push(UndoEntry::Create { label: "Extract", paths: made });
        res
    }

    /// Progress callback for archive code.
    fn tick(&mut self, name: Option<&str>, bytes: u64) -> bool {
        if let Some(n) = name {
            self.current = n.to_string();
        }
        self.bytes_done += bytes;
        self.emit(JobStatus::Running, false);
        self.checkpoint().is_ok()
    }

    fn compress(&mut self, sources: &[PathBuf], out: &Path) -> Result<()> {
        self.measure_all(sources);
        self.begin(out)?;
        archive::create_archive(sources, out, &mut |name, n| {
            self.files_done += name.is_some() as usize;
            self.tick(name, n)
        })?;
        self.undo.push(UndoEntry::Create { label: "Compress", paths: vec![out.to_path_buf()] });
        self.produced(out.to_path_buf());
        Ok(())
    }

    // --- copy and move -----------------------------------------------------------------------

    fn measure_all(&mut self, sources: &[PathBuf]) {
        self.measured = true;
        for s in sources {
            let ctl = self.ctl.clone();
            let (f, b) = util::measure(s, &|| !ctl.is_cancelled());
            self.files_total += f.max(1);
            self.bytes_total += b;
        }
        self.emit(JobStatus::Running, true);
    }

    fn transfer_all(&mut self, sources: &[PathBuf], dest_dir: &Path) -> Result<()> {
        let dest = std::fs::metadata(dest_dir).map_err(|e| ThunderError::from_io(dest_dir, e))?;
        if !dest.is_dir() {
            return Err(ThunderError::Op(format!("{} is not a folder", dest_dir.display())));
        }
        let elsewhere = |s: &PathBuf| {
            std::fs::symlink_metadata(s).map(|m| m.dev() != dest.dev()).unwrap_or(false)
        };
        let crossing = sources.iter().any(elsewhere);
        if self.moving && !crossing {
            // Plain renames; walking the trees would take longer than the move itself.
            self.files_total = sources.len();
        } else {
            self.measure_all(sources);
        }
        if crossing {
            // On the same disk the filesystem may share blocks, so only a different one is checked.
            if let Some(free) = util::free_space(dest_dir).filter(|f| *f < self.bytes_total) {
                if sources.iter().all(elsewhere) {
                    return Err(ThunderError::Op(format!(
                        "Not enough space in {}: {} needed, {} free",
                        dest_dir.display(),
                        format_bytes(self.bytes_total),
                        format_bytes(free)
                    )));
                }
            }
        }
        self.dirty.push(dest_dir.to_path_buf());
        for src in sources {
            self.transfer_item(src, dest_dir)?;
        }
        Ok(())
    }

    fn transfer_item(&mut self, src: &Path, dest_dir: &Path) -> Result<()> {
        self.touch_parent(src);
        let name = file_name(src)?;
        let skipped = self.skipped;
        let into_itself = self.guarded(src, |j| {
            let dir = std::fs::symlink_metadata(src)
                .map_err(|e| ThunderError::from_io(src, e))?
                .is_dir();
            if dir && is_same_or_inside(dest_dir, src) {
                return Err(ThunderError::Op(format!(
                    "The folder “{}” cannot be {} into itself",
                    display_name(src),
                    if j.moving { "moved" } else { "copied" }
                )));
            }
            Ok(())
        })?;
        if into_itself.is_none() {
            return Ok(());
        }
        let first = self.transfers.len();
        self.transfer(src, &dest_dir.join(name), true)?;
        self.finish_moved_item(dest_dir);
        if self.transfers.len() > first || self.skipped == skipped {
            self.completed_items += 1;
        }
        if let Some(t) = self.transfers.get(first).filter(|t| t.src == src) {
            self.results.push(t.dst.clone());
        } else if self.skipped == skipped {
            self.results.push(dest_dir.join(name));
        }
        self.flush_transfers();
        Ok(())
    }

    /// Transfers one item and everything below it. `record` is false inside folders that were
    /// created by this job, because undoing the folder already covers them.
    fn transfer(&mut self, src: &Path, dst: &Path, record: bool) -> Result<Outcome> {
        let res = self.guarded(src, |j| j.transfer_once(src, dst, record))?;
        Ok(res.unwrap_or(Outcome::Kept))
    }

    fn transfer_once(&mut self, src: &Path, dst: &Path, record: bool) -> Result<Outcome> {
        self.begin(src)?;
        let meta = std::fs::symlink_metadata(src).map_err(|e| ThunderError::from_io(src, e))?;
        let mut dst = dst.to_path_buf();
        let (mut replace, mut merge) = (false, false);

        if let Ok(there) = std::fs::symlink_metadata(&dst) {
            if resolve_parent(src) == resolve_parent(&dst) {
                if self.moving {
                    self.credit(src);
                    return Ok(Outcome::Done);
                }
                dst = unique_copy_path(&dst, meta.is_dir());
            } else {
                match self.resolve_conflict(src, &meta, &dst, &there)? {
                    ConflictAction::Skip => {
                        self.credit(src);
                        self.skipped += 1;
                        return Ok(Outcome::Kept);
                    }
                    ConflictAction::Rename => dst = unique_copy_path(&dst, meta.is_dir()),
                    ConflictAction::Overwrite | ConflictAction::Merge => {
                        if meta.is_dir() && there.is_dir() {
                            merge = true;
                        } else if there.is_dir() {
                            return Err(ThunderError::Op(format!(
                                "A folder named “{}” is in the way and will not be replaced by a file",
                                display_name(&dst)
                            )));
                        } else {
                            replace = true;
                        }
                    }
                }
            }
        }

        if replace && meta.is_dir() {
            return self.replace_file_with_dir(src, &dst, record);
        }
        if self.moving && !merge {
            let renamed = if replace {
                std::fs::rename(src, &dst)
            } else {
                rename_noreplace(src, &dst)
            };
            match renamed {
                Ok(()) => {
                    // Renaming between two hard links of one file does nothing.
                    if replace && exists(src) {
                        std::fs::remove_file(src).map_err(|e| ThunderError::from_io(src, e))?;
                    }
                    self.credit(&dst);
                    self.replaced += usize::from(replace);
                    if record {
                        self.transfers.push(Transfer { src: src.into(), dst, copied: false });
                    }
                    return Ok(Outcome::Done);
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                Err(e) => return Err(io_for_rename(src, &dst, e)),
            }
        }

        if meta.is_dir() {
            return self.transfer_dir(src, dst, &meta, merge, record);
        }
        if meta.is_file() {
            let mut stopped = false;
            let res = copy_regular(src, &dst, replace, &mut |n| {
                self.bytes_done += n;
                self.emit(JobStatus::Running, false);
                stopped = self.checkpoint().is_err();
                !stopped
            });
            res?;
        } else if replace {
            let tmp = temp_sibling(&dst);
            copy_special(src, &tmp, &meta)?;
            if let Err(e) = std::fs::rename(&tmp, &dst) {
                let _ = std::fs::remove_file(&tmp);
                return Err(ThunderError::from_io(&dst, e));
            }
        } else {
            copy_special(src, &dst, &meta)?;
        }
        self.files_done += 1;
        self.replaced += usize::from(replace);
        // A replaced file cannot be brought back, and removing its replacement would only make
        // things worse, so undoing a copy leaves it alone.
        if record && (self.moving || !replace) {
            self.transfers.push(Transfer { src: src.into(), dst, copied: true });
        }
        if self.moving {
            self.leftovers.push(Leftover { path: src.into(), is_dir: false, stamp: stamp(&meta) });
        }
        Ok(Outcome::Done)
    }

    fn transfer_dir(
        &mut self,
        src: &Path,
        dst: PathBuf,
        meta: &Metadata,
        merge: bool,
        record: bool,
    ) -> Result<Outcome> {
        let names = list_names(src)?;
        if !merge {
            create_private_dir(&dst)?;
            if record {
                self.transfers.push(Transfer { src: src.into(), dst: dst.clone(), copied: true });
            }
        }
        let mut outcome = Outcome::Done;
        let mut res = Ok(());
        for name in names {
            match self.transfer(&src.join(&name), &dst.join(&name), record && merge) {
                Ok(Outcome::Done) => {}
                Ok(Outcome::Kept) => outcome = Outcome::Kept,
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        if !merge {
            // Also after a cancel, so what was copied is not left with temporary permissions.
            copy_metadata(src, &dst, meta);
        }
        res?;
        if self.moving && outcome == Outcome::Done {
            self.leftovers.push(Leftover { path: src.into(), is_dir: true, stamp: stamp(meta) });
        }
        Ok(outcome)
    }

    fn replace_file_with_dir(&mut self, src: &Path, dst: &Path, record: bool) -> Result<Outcome> {
        let aside = temp_sibling(dst);
        rename_noreplace(dst, &aside).map_err(|e| ThunderError::from_io(dst, e))?;
        let res = self.transfer_once(src, dst, record);
        if res.is_ok() {
            let _ = std::fs::remove_file(&aside);
            self.replaced += 1;
        } else {
            let back = unique_path(dst, false);
            let _ = rename_noreplace(&aside, &back);
        }
        res
    }

    /// Deletes the sources of a finished cross-disk item and folders emptied by a merge.
    fn finish_moved_item(&mut self, dest_dir: &Path) {
        let left = std::mem::take(&mut self.leftovers);
        if left.iter().any(|l| !l.is_dir) {
            util::sync_filesystem(dest_dir);
        }
        for l in left {
            let res = if l.is_dir {
                std::fs::remove_dir(&l.path)
            } else {
                match std::fs::symlink_metadata(&l.path) {
                    Ok(m) if stamp(&m) == l.stamp => std::fs::remove_file(&l.path),
                    Ok(_) => Err(std::io::Error::other("it changed while being moved")),
                    Err(e) => Err(e),
                }
            };
            match res {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) if self.warning.is_none() => {
                    self.warning = Some(format!(
                        "Copied, but the original {} could not be removed: {e}",
                        l.path.display()
                    ));
                }
                _ => {}
            }
        }
        for t in &mut self.transfers {
            t.copied = false;
        }
    }

    /// Turns finished transfers into undo entries. Copies whose sources were not deleted yet,
    /// because a move was interrupted, are undone by removing the copy.
    fn flush_transfers(&mut self) {
        self.leftovers.clear();
        let moving = self.moving;
        let (copied, moved): (Vec<_>, Vec<_>) = std::mem::take(&mut self.transfers)
            .into_iter()
            .partition(|t| !moving || t.copied);
        let pairs = |v: Vec<Transfer>| v.into_iter().map(|t| (t.src, t.dst)).collect::<Vec<_>>();
        for (entry, items) in [(true, pairs(moved)), (false, pairs(copied))] {
            if items.is_empty() {
                continue;
            }
            // Keep one entry per kind instead of one per item.
            match (self.undo.last_mut(), entry) {
                (Some(UndoEntry::Move { pairs }), true) => pairs.extend(items),
                (Some(UndoEntry::Copy { pairs }), false) => pairs.extend(items),
                (_, true) => self.undo.push(UndoEntry::Move { pairs: items }),
                (_, false) => self.undo.push(UndoEntry::Copy { pairs: items }),
            }
        }
    }
}

fn file_name(p: &Path) -> Result<&std::ffi::OsStr> {
    p.file_name()
        .ok_or_else(|| ThunderError::Op(format!("{} cannot be used here", p.display())))
}

fn display_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

pub fn count_items(n: usize) -> String {
    if n == 1 {
        "1 item".into()
    } else {
        format!("{n} items")
    }
}

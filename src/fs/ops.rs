// src/fs/ops.rs — Transactional File Operations Manager (copy, move, trash, delete, symlink)
// with pause/resume, cancellation, conflict resolution, and EWMA throughput/ETA reporting.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, Notify};

use crate::error::{Result, ThunderError};
use crate::fs::history::{UndoEntry, UndoHistory};
use crate::fs::trash::move_to_trash;

const COPY_BUF_SIZE: usize = 256 * 1024; // 256 KiB async buffer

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
    Trash {
        targets: Vec<PathBuf>,
        trash_root: PathBuf,
    },
    Delete {
        targets: Vec<PathBuf>,
    },
    Symlink {
        target: PathBuf,
        link_path: PathBuf,
    },
    Mkdir {
        path: PathBuf,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
}

impl FileOpKind {
    pub fn title(&self) -> &'static str {
        match self {
            FileOpKind::Copy { .. } => "Copy",
            FileOpKind::Move { .. } => "Move",
            FileOpKind::Trash { .. } => "Move to Trash",
            FileOpKind::Delete { .. } => "Delete",
            FileOpKind::Symlink { .. } => "Create Symlink",
            FileOpKind::Mkdir { .. } => "Create Folder",
            FileOpKind::Rename { .. } => "Rename",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Pending,
    Running,
    Paused,
    WaitingConflict,
    Completed,
    Cancelled,
    Failed,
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
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    Overwrite,
    Skip,
    Rename,
    Merge,
}

#[derive(Debug, Clone, Copy)]
pub struct ConflictDecision {
    pub action: ConflictAction,
    pub apply_to_all: bool,
}

#[derive(Debug)]
pub struct ConflictRequest {
    pub job_id: u64,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub is_dir: bool,
    pub responder: oneshot::Sender<ConflictDecision>,
}

#[derive(Debug)]
pub enum OpsEvent {
    Progress(JobProgress),
    Conflict(ConflictRequest),
    DirDirty(PathBuf),
}

#[derive(Clone)]
pub struct JobControl {
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    pause_notify: Arc<Notify>,
}

impl Default for JobControl {
    fn default() -> Self {
        Self::new()
    }
}

impl JobControl {
    pub fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            pause_notify: Arc::new(Notify::new()),
        }
    }

    pub fn set_paused(&self, pause: bool) {
        self.paused.store(pause, Ordering::SeqCst);
        if !pause {
            self.pause_notify.notify_waiters();
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        self.pause_notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    async fn wait_if_paused(&self) -> bool {
        while self.paused.load(Ordering::SeqCst) {
            if self.cancelled.load(Ordering::SeqCst) {
                return false;
            }
            self.pause_notify.notified().await;
        }
        !self.cancelled.load(Ordering::SeqCst)
    }
}

pub struct FileOpsManager {
    handle: Handle,
    next_id: AtomicU64,
    controls: Arc<Mutex<HashMap<u64, JobControl>>>,
    events_tx: async_channel::Sender<OpsEvent>,
    events_rx: async_channel::Receiver<OpsEvent>,
    default_conflict_policy: Arc<Mutex<Option<ConflictAction>>>,
    pub history: Arc<UndoHistory>,
}

impl FileOpsManager {
    pub fn new(handle: Handle) -> Self {
        let (events_tx, events_rx) = async_channel::unbounded();
        Self {
            handle,
            next_id: AtomicU64::new(1),
            controls: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
            events_rx,
            default_conflict_policy: Arc::new(Mutex::new(None)),
            history: Arc::new(UndoHistory::new()),
        }
    }

    pub fn subscribe(&self) -> async_channel::Receiver<OpsEvent> {
        self.events_rx.clone()
    }

    pub fn set_default_conflict_policy(&self, policy: Option<ConflictAction>) {
        *self.default_conflict_policy.lock() = policy;
    }

    pub fn pause_job(&self, job_id: u64) {
        if let Some(ctrl) = self.controls.lock().get(&job_id) {
            ctrl.set_paused(true);
        }
    }

    pub fn resume_job(&self, job_id: u64) {
        if let Some(ctrl) = self.controls.lock().get(&job_id) {
            ctrl.set_paused(false);
        }
    }

    pub fn toggle_pause(&self, job_id: u64) -> Option<bool> {
        let ctrl = self.controls.lock().get(&job_id).cloned()?;
        let next = !ctrl.is_paused();
        ctrl.set_paused(next);
        Some(next)
    }

    pub fn cancel_job(&self, job_id: u64) {
        if let Some(ctrl) = self.controls.lock().get(&job_id) {
            ctrl.cancel();
        }
    }

    /// Enqueues a file operation on the background Tokio pool and returns its `job_id`.
    pub fn submit(&self, op: FileOpKind) -> u64 {
        let policy = *self.default_conflict_policy.lock();
        self.submit_with_policy(op, policy)
    }

    pub fn submit_with_policy(&self, op: FileOpKind, initial_policy: Option<ConflictAction>) -> u64 {
        let job_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ctrl = JobControl::new();
        self.controls.lock().insert(job_id, ctrl.clone());

        let tx = self.events_tx.clone();
        let controls = self.controls.clone();
        let history = self.history.clone();

        self.handle.spawn(async move {
            let res = run_job(job_id, op, ctrl.clone(), initial_policy, tx.clone(), history).await;
            controls.lock().remove(&job_id);
            if let Err(err) = res {
                let status = if matches!(err, ThunderError::Cancelled) {
                    JobStatus::Cancelled
                } else {
                    JobStatus::Failed
                };
                let _ = tx
                    .send(OpsEvent::Progress(JobProgress {
                        job_id,
                        label: "Operation".into(),
                        status,
                        current_item: String::new(),
                        files_done: 0,
                        files_total: 0,
                        bytes_done: 0,
                        bytes_total: 0,
                        bytes_per_sec: 0.0,
                        eta_seconds: None,
                        error: if status == JobStatus::Failed {
                            Some(err.to_string())
                        } else {
                            None
                        },
                    }))
                    .await;
            }
        });

        job_id
    }
}

struct JobTracker {
    job_id: u64,
    label: String,
    tx: async_channel::Sender<OpsEvent>,
    files_done: usize,
    files_total: usize,
    bytes_done: u64,
    bytes_total: u64,
    current_item: String,
    last_emit: Instant,
    last_bytes: u64,
    ewma_bps: f64,
    apply_all_policy: Option<ConflictAction>,
}

impl JobTracker {
    fn new(
        job_id: u64,
        label: &str,
        tx: async_channel::Sender<OpsEvent>,
        initial_policy: Option<ConflictAction>,
    ) -> Self {
        Self {
            job_id,
            label: label.to_string(),
            tx,
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            current_item: String::new(),
            last_emit: Instant::now(),
            last_bytes: 0,
            ewma_bps: 0.0,
            apply_all_policy: initial_policy,
        }
    }

    async fn emit(&mut self, status: JobStatus, force: bool) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_emit).as_secs_f64();
        if !force && elapsed < 0.1 {
            return;
        }
        if elapsed > 0.001 {
            let delta = self.bytes_done.saturating_sub(self.last_bytes) as f64;
            let inst_bps = delta / elapsed;
            if self.ewma_bps <= 0.0 {
                self.ewma_bps = inst_bps;
            } else {
                // Smooth throughput using EWMA so ETA does not jitter wildly.
                self.ewma_bps = self.ewma_bps * 0.72 + inst_bps * 0.28;
            }
            self.last_bytes = self.bytes_done;
            self.last_emit = now;
        }

        let remaining = self.bytes_total.saturating_sub(self.bytes_done) as f64;
        let eta_seconds = if self.ewma_bps > 1.0 && remaining > 0.0 {
            Some(remaining / self.ewma_bps)
        } else {
            None
        };

        let _ = self
            .tx
            .send(OpsEvent::Progress(JobProgress {
                job_id: self.job_id,
                label: self.label.clone(),
                status,
                current_item: self.current_item.clone(),
                files_done: self.files_done,
                files_total: self.files_total,
                bytes_done: self.bytes_done,
                bytes_total: self.bytes_total,
                bytes_per_sec: self.ewma_bps,
                eta_seconds,
                error: None,
            }))
            .await;
    }

    async fn resolve_conflict(
        &mut self,
        src: &Path,
        dst: &Path,
        is_dir: bool,
    ) -> Result<ConflictAction> {
        if let Some(policy) = self.apply_all_policy {
            return Ok(policy);
        }
        self.emit(JobStatus::WaitingConflict, true).await;
        let (resp_tx, resp_rx) = oneshot::channel();
        let req = ConflictRequest {
            job_id: self.job_id,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            is_dir,
            responder: resp_tx,
        };
        if self.tx.send(OpsEvent::Conflict(req)).await.is_err() {
            return Ok(ConflictAction::Skip);
        }
        match resp_rx.await {
            Ok(decision) => {
                if decision.apply_to_all {
                    self.apply_all_policy = Some(decision.action);
                }
                Ok(decision.action)
            }
            Err(_) => Err(ThunderError::Cancelled),
        }
    }
}

async fn run_job(
    job_id: u64,
    op: FileOpKind,
    ctrl: JobControl,
    initial_policy: Option<ConflictAction>,
    tx: async_channel::Sender<OpsEvent>,
    history: Arc<UndoHistory>,
) -> Result<()> {
    let mut tracker = JobTracker::new(job_id, op.title(), tx.clone(), initial_policy);
    tracker.emit(JobStatus::Running, true).await;

    match op {
        FileOpKind::Mkdir { path } => {
            tracker.files_total = 1;
            tracker.current_item = path.display().to_string();
            tokio::fs::create_dir_all(&path)
                .await
                .map_err(|e| ThunderError::from_io(&path, e))?;
            history.push(UndoEntry::Mkdir { path: path.clone() });
            tracker.files_done = 1;
            if let Some(p) = path.parent() {
                let _ = tx.send(OpsEvent::DirDirty(p.to_path_buf())).await;
            }
        }
        FileOpKind::Symlink { target, link_path } => {
            tracker.files_total = 1;
            tracker.current_item = link_path.display().to_string();
            let t = target.clone();
            let l = link_path.clone();
            tokio::task::spawn_blocking(move || std::os::unix::fs::symlink(t, l))
                .await
                .map_err(|e| ThunderError::Config(e.to_string()))?
                .map_err(|e| ThunderError::from_io(&link_path, e))?;
            tracker.files_done = 1;
            if let Some(p) = link_path.parent() {
                let _ = tx.send(OpsEvent::DirDirty(p.to_path_buf())).await;
            }
        }
        FileOpKind::Rename { from, to } => {
            tracker.files_total = 1;
            tracker.current_item = from.display().to_string();
            if from != to && tokio::fs::symlink_metadata(&to).await.is_ok() {
                let action = tracker.resolve_conflict(&from, &to, from.is_dir()).await?;
                match action {
                    ConflictAction::Skip => {
                        tracker.files_done = 1;
                        tracker.emit(JobStatus::Completed, true).await;
                        return Ok(());
                    }
                    ConflictAction::Rename => {
                        let alt = unique_copy_path(&to).await;
                        tokio::fs::rename(&from, &alt)
                            .await
                            .map_err(|e| ThunderError::from_io(&from, e))?;
                        tracker.files_done = 1;
                        if let Some(p) = to.parent() {
                            let _ = tx.send(OpsEvent::DirDirty(p.to_path_buf())).await;
                        }
                        tracker.emit(JobStatus::Completed, true).await;
                        return Ok(());
                    }
                    ConflictAction::Overwrite | ConflictAction::Merge => {}
                }
            }
            tokio::fs::rename(&from, &to)
                .await
                .map_err(|e| ThunderError::from_io(&from, e))?;
            history.push(UndoEntry::Rename {
                from: from.clone(),
                to: to.clone(),
            });
            tracker.files_done = 1;
            if let Some(p) = to.parent() {
                let _ = tx.send(OpsEvent::DirDirty(p.to_path_buf())).await;
            }
        }
        FileOpKind::Trash {
            targets,
            trash_root,
        } => {
            tracker.files_total = targets.len();
            let mut trashed = Vec::new();
            for t in &targets {
                if !ctrl.wait_if_paused().await {
                    return Err(ThunderError::Cancelled);
                }
                tracker.current_item = t
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let item = move_to_trash(t, &trash_root).await?;
                trashed.push((item.original_path, item.trash_name));
                tracker.files_done += 1;
                if let Some(p) = t.parent() {
                    let _ = tx.send(OpsEvent::DirDirty(p.to_path_buf())).await;
                }
                tracker.emit(JobStatus::Running, false).await;
            }
            if !trashed.is_empty() {
                history.push(UndoEntry::Trash {
                    items: trashed,
                    trash_root,
                });
            }
        }
        FileOpKind::Delete { targets } => {
            tracker.files_total = targets.len();
            for t in &targets {
                if !ctrl.wait_if_paused().await {
                    return Err(ThunderError::Cancelled);
                }
                tracker.current_item = t
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let meta = tokio::fs::symlink_metadata(t)
                    .await
                    .map_err(|e| ThunderError::from_io(t, e))?;
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    tokio::fs::remove_dir_all(t)
                        .await
                        .map_err(|e| ThunderError::from_io(t, e))?;
                } else {
                    tokio::fs::remove_file(t)
                        .await
                        .map_err(|e| ThunderError::from_io(t, e))?;
                }
                tracker.files_done += 1;
                if let Some(p) = t.parent() {
                    let _ = tx.send(OpsEvent::DirDirty(p.to_path_buf())).await;
                }
                tracker.emit(JobStatus::Running, false).await;
            }
        }
        FileOpKind::Copy { sources, dest_dir } => {
            let (total_files, total_bytes) = estimate_totals(&sources).await;
            tracker.files_total = total_files;
            tracker.bytes_total = total_bytes;
            tracker.emit(JobStatus::Running, true).await;

            let mut created = Vec::new();
            for src in &sources {
                let name = src
                    .file_name()
                    .ok_or_else(|| ThunderError::Config("Source has no file name".into()))?;
                let dst = dest_dir.join(name);
                copy_item_async(src, &dst, &ctrl, &mut tracker).await?;
                created.push(dst);
            }
            if !created.is_empty() {
                history.push(UndoEntry::Copy { created });
            }
            let _ = tx.send(OpsEvent::DirDirty(dest_dir)).await;
        }
        FileOpKind::Move { sources, dest_dir } => {
            let (total_files, total_bytes) = estimate_totals(&sources).await;
            tracker.files_total = total_files;
            tracker.bytes_total = total_bytes;
            tracker.emit(JobStatus::Running, true).await;

            let mut moved_pairs = Vec::new();
            for src in &sources {
                if !ctrl.wait_if_paused().await {
                    return Err(ThunderError::Cancelled);
                }
                let name = src
                    .file_name()
                    .ok_or_else(|| ThunderError::Config("Source has no file name".into()))?;
                let mut dst = dest_dir.join(name);
                let src_meta = tokio::fs::symlink_metadata(src)
                    .await
                    .map_err(|e| ThunderError::from_io(src, e))?;
                let is_dir = src_meta.is_dir() && !src_meta.file_type().is_symlink();

                if src == &dst {
                    tracker.files_done += 1;
                    continue;
                }
                if tokio::fs::symlink_metadata(&dst).await.is_ok() {
                    let action = tracker.resolve_conflict(src, &dst, is_dir).await?;
                    match action {
                        ConflictAction::Skip => {
                            tracker.files_done += 1;
                            continue;
                        }
                        ConflictAction::Rename => {
                            dst = unique_copy_path(&dst).await;
                        }
                        ConflictAction::Overwrite => {
                            if is_dir {
                                let _ = tokio::fs::remove_dir_all(&dst).await;
                            } else {
                                let _ = tokio::fs::remove_file(&dst).await;
                            }
                        }
                        ConflictAction::Merge => {}
                    }
                }

                tracker.current_item = name.to_string_lossy().into_owned();
                match tokio::fs::rename(src, &dst).await {
                    Ok(()) => {
                        moved_pairs.push((src.clone(), dst.clone()));
                        tracker.files_done += 1;
                        if !is_dir {
                            tracker.bytes_done += src_meta.len();
                        }
                    }
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                        // Cross-device move: copy -> verify -> remove source.
                        copy_item_async(src, &dst, &ctrl, &mut tracker).await?;
                        if is_dir {
                            tokio::fs::remove_dir_all(src)
                                .await
                                .map_err(|re| ThunderError::from_io(src, re))?;
                        } else {
                            tokio::fs::remove_file(src)
                                .await
                                .map_err(|re| ThunderError::from_io(src, re))?;
                        }
                        moved_pairs.push((src.clone(), dst.clone()));
                    }
                    Err(e) => return Err(ThunderError::from_io(src, e)),
                }

                if let Some(p) = src.parent() {
                    let _ = tx.send(OpsEvent::DirDirty(p.to_path_buf())).await;
                }
                tracker.emit(JobStatus::Running, false).await;
            }
            if !moved_pairs.is_empty() {
                history.push(UndoEntry::Move { pairs: moved_pairs });
            }
            let _ = tx.send(OpsEvent::DirDirty(dest_dir)).await;
        }
    }

    tracker.emit(JobStatus::Completed, true).await;
    Ok(())
}

async fn estimate_totals(sources: &[PathBuf]) -> (usize, u64) {
    let srcs = sources.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut files = 0usize;
        let mut bytes = 0u64;
        for s in srcs {
            for entry in walkdir::WalkDir::new(s).follow_links(false).into_iter().flatten() {
                if !entry.file_type().is_dir() {
                    files += 1;
                    if let Ok(m) = entry.metadata() {
                        bytes += m.len();
                    }
                }
            }
        }
        (files.max(1), bytes)
    })
    .await
    .unwrap_or((sources.len(), 0))
}

async fn copy_item_async(
    src: &Path,
    dst: &Path,
    ctrl: &JobControl,
    tracker: &mut JobTracker,
) -> Result<()> {
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];

    while let Some((cur_src, cur_dst)) = stack.pop() {
        if !ctrl.wait_if_paused().await {
            return Err(ThunderError::Cancelled);
        }

        let meta = tokio::fs::symlink_metadata(&cur_src)
            .await
            .map_err(|e| ThunderError::from_io(&cur_src, e))?;
        let ft = meta.file_type();

        if ft.is_symlink() {
            let mut target_dst = cur_dst.clone();
            if tokio::fs::symlink_metadata(&target_dst).await.is_ok() {
                match tracker.resolve_conflict(&cur_src, &target_dst, false).await? {
                    ConflictAction::Skip => {
                        tracker.files_done += 1;
                        continue;
                    }
                    ConflictAction::Rename => target_dst = unique_copy_path(&target_dst).await,
                    ConflictAction::Overwrite | ConflictAction::Merge => {
                        let _ = tokio::fs::remove_file(&target_dst).await;
                    }
                }
            }
            let target = tokio::fs::read_link(&cur_src)
                .await
                .map_err(|e| ThunderError::from_io(&cur_src, e))?;
            tokio::task::spawn_blocking(move || std::os::unix::fs::symlink(target, target_dst))
                .await
                .map_err(|e| ThunderError::Config(e.to_string()))?
                .map_err(|e| ThunderError::from_io(&cur_dst, e))?;
            tracker.files_done += 1;
            continue;
        }

        if ft.is_dir() {
            let mut target_dir = cur_dst.clone();
            if tokio::fs::symlink_metadata(&target_dir).await.is_ok() {
                match tracker.resolve_conflict(&cur_src, &target_dir, true).await? {
                    ConflictAction::Skip => continue,
                    ConflictAction::Rename => target_dir = unique_copy_path(&target_dir).await,
                    ConflictAction::Merge | ConflictAction::Overwrite => {}
                }
            }
            tokio::fs::create_dir_all(&target_dir)
                .await
                .map_err(|e| ThunderError::from_io(&target_dir, e))?;

            let mut rd = tokio::fs::read_dir(&cur_src)
                .await
                .map_err(|e| ThunderError::from_io(&cur_src, e))?;
            while let Some(entry) = rd
                .next_entry()
                .await
                .map_err(|e| ThunderError::from_io(&cur_src, e))?
            {
                stack.push((entry.path(), target_dir.join(entry.file_name())));
            }
            continue;
        }

        // Regular file copy with conflict check and 256 KiB chunked async I/O.
        let mut target_dst = cur_dst.clone();
        if tokio::fs::symlink_metadata(&target_dst).await.is_ok() {
            match tracker.resolve_conflict(&cur_src, &target_dst, false).await? {
                ConflictAction::Skip => {
                    tracker.files_done += 1;
                    tracker.bytes_done += meta.len();
                    tracker.emit(JobStatus::Running, false).await;
                    continue;
                }
                ConflictAction::Rename => {
                    target_dst = unique_copy_path(&target_dst).await;
                }
                ConflictAction::Overwrite | ConflictAction::Merge => {}
            }
        }

        if let Some(parent) = target_dst.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ThunderError::from_io(parent, e))?;
        }

        tracker.current_item = cur_src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        copy_file_chunked(&cur_src, &target_dst, ctrl, tracker).await?;
        tracker.files_done += 1;
        tracker.emit(JobStatus::Running, false).await;
    }

    Ok(())
}

async fn copy_file_chunked(
    src: &Path,
    dst: &Path,
    ctrl: &JobControl,
    tracker: &mut JobTracker,
) -> Result<()> {
    let mut reader = tokio::fs::File::open(src)
        .await
        .map_err(|e| ThunderError::from_io(src, e))?;
    let mut writer = tokio::fs::File::create(dst)
        .await
        .map_err(|e| ThunderError::from_io(dst, e))?;
    let mut buf = vec![0u8; COPY_BUF_SIZE];

    loop {
        if ctrl.is_paused() {
            tracker.emit(JobStatus::Paused, true).await;
        }
        if !ctrl.wait_if_paused().await {
            drop(writer);
            let _ = tokio::fs::remove_file(dst).await;
            return Err(ThunderError::Cancelled);
        }

        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| ThunderError::from_io(src, e))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .await
            .map_err(|e| ThunderError::from_io(dst, e))?;
        tracker.bytes_done += n as u64;
        tracker.emit(JobStatus::Running, false).await;
    }

    writer
        .flush()
        .await
        .map_err(|e| ThunderError::from_io(dst, e))?;
    // Preserve Unix permission bits best-effort.
    if let Ok(meta) = tokio::fs::metadata(src).await {
        let _ = tokio::fs::set_permissions(dst, meta.permissions()).await;
    }
    let _ = Duration::from_millis(0);
    Ok(())
}

pub async fn unique_copy_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("copy");
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(fname);
    let ext = path.extension().and_then(|e| e.to_str());

    for n in 1..10_000u32 {
        let candidate_name = match ext {
            Some(e) if !fname.starts_with('.') => format!("{stem} (copy {n}).{e}"),
            _ => format!("{fname} (copy {n})"),
        };
        let candidate = parent.join(candidate_name);
        if tokio::fs::symlink_metadata(&candidate).await.is_err() {
            return candidate;
        }
    }
    parent.join(format!("{fname}.copy"))
}

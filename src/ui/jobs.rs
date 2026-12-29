// src/ui/jobs.rs — Runs file operations, follows their progress and asks when one needs an answer
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use gtk4::prelude::*;
use gtk4::{gio, glib, Application, Window};

use crate::fs::ops::{FileOpKind, JobProgress, JobStatus, OpsEvent};
use crate::ui::context::{AppContext, AppEvent, Signal};
use crate::ui::dialogs;

/// How long a finished job stays in the list.
const KEEP_FINISHED_SECS: u32 = 20;

type Waiter = Box<dyn FnOnce(&JobProgress)>;

/// A short message for the user, with an optional button to take the action back.
#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub undo: bool,
}

#[derive(Default)]
pub struct JobCenter {
    jobs: RefCell<BTreeMap<u64, JobProgress>>,
    waiters: RefCell<HashMap<u64, Waiter>>,
    app: RefCell<Option<Application>>,
    /// Keeps the program running while work goes on without a window.
    hold: RefCell<Option<gio::ApplicationHoldGuard>>,
    pub toasts: Signal<Toast>,
    quitting: Cell<bool>,
}

impl JobCenter {
    /// Current jobs and those that finished a moment ago, oldest first.
    pub fn list(&self) -> Vec<JobProgress> {
        self.jobs.borrow().values().cloned().collect()
    }

    pub fn running(&self) -> usize {
        self.jobs.borrow().values().filter(|j| !j.status.is_finished()).count()
    }

    pub fn toast(&self, text: &str) {
        self.toasts.emit(&Toast { text: text.to_string(), undo: false });
    }

    /// The window dialogs belong to.
    pub fn active_window(&self) -> Option<Window> {
        self.app.borrow().as_ref().and_then(|a| a.active_window())
    }

    /// Ends the program without waiting for work in progress.
    pub fn set_quitting(&self) {
        self.quitting.set(true);
        self.hold.replace(None);
    }

    fn update_hold(&self) {
        let busy = self.running() > 0 && !self.quitting.get();
        let mut hold = self.hold.borrow_mut();
        if busy && hold.is_none() {
            *hold = self.app.borrow().as_ref().map(|a| a.hold());
        } else if !busy {
            *hold = None;
        }
    }
}

impl AppContext {
    pub fn submit(&self, op: FileOpKind) -> u64 {
        self.submit_then(op, |_| {})
    }

    /// Starts an operation and calls `done` on the main thread when it has finished.
    pub fn submit_then(&self, op: FileOpKind, done: impl FnOnce(&JobProgress) + 'static) -> u64 {
        let ctx = self.clone();
        let moves: Vec<(PathBuf, PathBuf)> = match &op {
            FileOpKind::Rename { from, to } => vec![(from.clone(), to.clone())],
            FileOpKind::BulkRename { pairs } => pairs.clone(),
            FileOpKind::Move { sources, .. } => sources.iter().map(|s| (s.clone(), PathBuf::new())).collect(),
            _ => Vec::new(),
        };
        let undoable = !matches!(op, FileOpKind::Delete { .. } | FileOpKind::EmptyTrash { .. } | FileOpKind::Restore { .. });
        let quiet = matches!(op, FileOpKind::ExtractMembers { temporary: true, .. });
        let id = self.runtime.ops.submit(op);
        let waiter = move |job: &JobProgress| {
            if job.status == JobStatus::Completed && job.error.is_none() {
                let mut moves = moves;
                // Moved items are reported in the order they were given.
                if moves.iter().any(|(_, to)| to.as_os_str().is_empty()) {
                    if job.results.len() == moves.len() {
                        moves.iter_mut().zip(&job.results).for_each(|(m, r)| m.1 = r.clone());
                    } else {
                        moves.clear();
                    }
                }
                ctx.items_renamed(moves);
            }
            done(job);
            if quiet && job.error.is_none() {
                return;
            }
            let text = match (&job.error, job.summary.is_empty()) {
                (Some(e), true) => format!("{} failed: {e}", job.label),
                (_, false) => job.summary.clone(),
                (None, true) => return,
            };
            let undo = undoable && job.status == JobStatus::Completed && ctx.runtime.ops.history.can_undo();
            ctx.jobs.toasts.emit(&Toast { text, undo });
        };
        self.jobs.waiters.borrow_mut().insert(id, Box::new(waiter));
        id
    }

    /// Listens to the operations engine for as long as the program runs.
    pub fn follow_jobs(&self, app: &Application) {
        self.jobs.app.replace(Some(app.clone()));
        let events = self.runtime.ops.subscribe();
        let ctx = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(evt) = events.recv().await {
                ctx.handle_ops_event(evt);
            }
        });
    }

    fn handle_ops_event(&self, evt: OpsEvent) {
        match evt {
            OpsEvent::Progress(job) => {
                let id = job.job_id;
                let finished = job.status.is_finished();
                self.jobs.jobs.borrow_mut().insert(id, job.clone());
                self.jobs.update_hold();
                if finished {
                    let waiter = self.jobs.waiters.borrow_mut().remove(&id);
                    if let Some(w) = waiter {
                        w(&job);
                    }
                    let ctx = self.clone();
                    glib::timeout_add_seconds_local_once(KEEP_FINISHED_SECS, move || {
                        ctx.jobs.jobs.borrow_mut().remove(&id);
                        ctx.events.emit(&AppEvent::Jobs);
                    });
                }
                self.events.emit(&AppEvent::Jobs);
            }
            OpsEvent::Conflict(req) => dialogs::open_conflict_dialog(self, req),
            OpsEvent::Error(req) => dialogs::open_error_dialog(self, req),
            OpsEvent::DirDirty(dir) => self.events.emit(&AppEvent::DirDirty(dir)),
        }
    }

    pub fn undo(&self, redo: bool) {
        let ctx = self.clone();
        glib::spawn_future_local(async move {
            let ops = ctx.runtime.ops.clone();
            let moves = ops.history.next_moves(redo);
            let task = ctx.runtime.spawn(async move {
                if redo { ops.history.redo().await } else { ops.history.undo().await }
            });
            let text = match task.await {
                Ok(Ok(Some((label, dirty)))) => {
                    ctx.items_renamed(moves);
                    dirty.into_iter().for_each(|d| ctx.events.emit(&AppEvent::DirDirty(d)));
                    format!("{} {label}", if redo { "Redid" } else { "Undid" })
                }
                Ok(Ok(None)) => format!("Nothing to {}", if redo { "redo" } else { "undo" }),
                Ok(Err(e)) => format!("Could not {}: {e}", if redo { "redo" } else { "undo" }),
                Err(_) => return,
            };
            ctx.jobs.toast(&text);
        });
    }
}

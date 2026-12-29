// src/fs/watcher.rs — Native Linux inotify watcher that reports which entries changed
use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;
use tokio::time::Instant;

use crate::error::{Result, ThunderError};

/// Above this many changed entries, listing the folder again is cheaper.
const MAX_NAMES: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub dir: PathBuf,
    /// The entries that were added, changed or removed; `None` when anything may have changed.
    pub names: Option<Vec<OsString>>,
}

#[derive(Debug, Clone)]
pub enum WatchEvent {
    DirectoryChanged(Changes),
    DirectoryRemoved(PathBuf),
}

#[derive(Default)]
struct Pending {
    names: HashSet<OsString>,
    everything: bool,
    gone: bool,
    /// Something other than a file being written to happened.
    structural: bool,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.names.is_empty() && !self.everything && !self.gone
    }
}

/// Watches `dir` and reports bursts of changes as one event. The wait is measured from the first
/// change, so a folder that never comes to rest is still refreshed.
///
/// Without inotify (out of watches, or not supported by the filesystem) the folder is polled.
pub async fn watch_directory(
    dir: PathBuf,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<WatchEvent>,
) -> Result<()> {
    let stopped = || cancel.load(Ordering::Relaxed) || tx.is_closed();
    let fd = match open_inotify(&dir) {
        Ok(fd) => fd,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES)) => {
            return Err(ThunderError::from_io(&dir, e));
        }
        Err(_) => return poll_directory(dir, &stopped, &tx).await,
    };
    // SAFETY: `OwnedFd` keeps the descriptor open and unchanged for as long as it lives.
    let fd = unsafe { AsyncFd::register(fd) }.map_err(|e| ThunderError::from_io(&dir, e.into()))?;

    let mut pending = Pending::default();
    let mut deadline = Instant::now();
    loop {
        if stopped() {
            return Ok(());
        }
        // The regular wake-up notices cancelling even when the folder is quiet.
        let wake = if pending.is_empty() { Instant::now() + Duration::from_millis(400) } else { deadline };
        match tokio::time::timeout_at(wake, fd.readable()).await {
            Ok(Ok(mut guard)) => {
                let was = (pending.is_empty(), pending.structural);
                drain(guard.get_inner(), &mut pending);
                guard.clear_ready();
                let quick = Instant::now() + Duration::from_millis(100);
                match (was, pending.structural) {
                    ((true, _), true) => deadline = quick,
                    // A file that is just growing needs no more than one update per second.
                    ((true, _), false) => deadline = Instant::now() + Duration::from_secs(1),
                    ((false, false), true) => deadline = deadline.min(quick),
                    _ => {}
                }
                if Instant::now() < deadline {
                    // Let a burst accumulate instead of waking up for each event.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
            }
            Ok(Err(e)) => return Err(ThunderError::from_io(&dir, e)),
            Err(_) if pending.is_empty() => continue,
            Err(_) => {}
        }
        let p = std::mem::take(&mut pending);
        // A moved folder may have been replaced by another one under the same name.
        let event = if p.gone && !dir.is_dir() {
            WatchEvent::DirectoryRemoved(dir.clone())
        } else {
            let all = p.everything || p.gone || p.names.len() > MAX_NAMES;
            let names = (!all).then(|| p.names.into_iter().collect());
            WatchEvent::DirectoryChanged(Changes { dir: dir.clone(), names })
        };
        if tx.send(event).await.is_err() {
            return Ok(());
        }
        if p.gone {
            if !dir.is_dir() {
                return Ok(());
            }
            add_watch(fd.get_ref(), &dir).map_err(|e| ThunderError::from_io(&dir, e))?;
        }
    }
}

fn open_inotify(dir: &Path) -> std::io::Result<OwnedFd> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    add_watch(&fd, dir)?;
    Ok(fd)
}

fn add_watch(fd: &OwnedFd, dir: &Path) -> std::io::Result<()> {
    let path = CString::new(dir.as_os_str().as_bytes())?;
    let mask = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_MODIFY
        | libc::IN_CLOSE_WRITE
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_ONLYDIR;
    match unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), mask) } {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Reads all queued events.
fn drain(fd: &OwnedFd, pending: &mut Pending) {
    const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        let Some(mut rest) = usize::try_from(n).ok().filter(|&n| n > 0).map(|n| &buf[..n]) else {
            return;
        };
        while rest.len() >= HEADER {
            // SAFETY: the kernel only returns whole events; the buffer may be unaligned.
            let ev = unsafe { std::ptr::read_unaligned(rest.as_ptr().cast::<libc::inotify_event>()) };
            let end = (HEADER + ev.len as usize).min(rest.len());
            let name = rest[HEADER..end].split(|&b| b == 0).next().unwrap_or_default();
            rest = &rest[end..];

            pending.gone |= ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_UNMOUNT) != 0;
            pending.everything |= ev.mask & libc::IN_Q_OVERFLOW != 0;
            // Without a name the event is about the folder itself, e.g. its own permissions.
            if !name.is_empty() {
                pending.structural |= ev.mask & libc::IN_MODIFY == 0;
                pending.names.insert(OsStr::from_bytes(name).to_owned());
                // The list of hidden names affects every entry.
                pending.everything |= name == b".hidden";
            }
        }
    }
}

async fn poll_directory(
    dir: PathBuf,
    stopped: &(dyn Fn() -> bool + Sync),
    tx: &async_channel::Sender<WatchEvent>,
) -> Result<()> {
    let stamp = |m: std::fs::Metadata| (m.dev(), m.ino(), m.mtime(), m.mtime_nsec());
    let mut last = tokio::fs::metadata(&dir).await.ok().map(stamp);
    let mut ticks = 0;
    while !stopped() {
        tokio::time::sleep(Duration::from_millis(400)).await;
        ticks += 1;
        if ticks % 5 != 0 {
            continue;
        }
        let now = match tokio::fs::metadata(&dir).await {
            Ok(m) => Some(stamp(m)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = tx.send(WatchEvent::DirectoryRemoved(dir)).await;
                return Ok(());
            }
            Err(_) => continue,
        };
        if now != last {
            last = now;
            let _ = tx.send(WatchEvent::DirectoryChanged(Changes { dir: dir.clone(), names: None })).await;
        }
    }
    Ok(())
}

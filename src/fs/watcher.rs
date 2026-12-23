// src/fs/watcher.rs — Native Linux inotify watcher wrapped in tokio::io::unix::AsyncFd
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;

use crate::error::{Result, ThunderError};

#[derive(Debug, Clone)]
pub enum WatchEvent {
    DirectoryChanged(PathBuf),
    DirectoryRemoved(PathBuf),
}

struct InotifyFd(RawFd);

impl AsRawFd for InotifyFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

impl Drop for InotifyFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

/// Spawns a debounced Linux `inotify` watcher for `dir`.
/// Coalesces rapid bursts (e.g. git checkout, unpacking) into a single refresh every 120ms.
pub async fn watch_directory(
    dir: PathBuf,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<WatchEvent>,
) -> Result<()> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(ThunderError::from_io(&dir, std::io::Error::last_os_error()));
    }
    let inotify = InotifyFd(fd);

    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| ThunderError::Config(format!("Invalid watch path: {e}")))?;
    let mask = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF;

    let wd = unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), c_path.as_ptr(), mask) };
    if wd < 0 {
        let err = std::io::Error::last_os_error();
        // Gracefully degrade when watch limit is exhausted (ENOSPC) or unsupported fs.
        if err.raw_os_error() == Some(libc::ENOSPC) {
            return Ok(());
        }
        return Err(ThunderError::from_io(&dir, err));
    }

    let async_fd = AsyncFd::new(inotify).map_err(|e| ThunderError::from_io(&dir, e))?;
    let mut buf = [0u8; 4096];
    let debounce = Duration::from_millis(120);
    let mut pending_change = false;
    let mut pending_removed = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }

        if pending_change || pending_removed {
            // Drain any additional events arriving within the debounce window.
            match tokio::time::timeout(debounce, async_fd.readable()).await {
                Ok(Ok(mut guard)) => {
                    let removed = drain_inotify(guard.get_inner().as_raw_fd(), &mut buf);
                    guard.clear_ready();
                    pending_removed |= removed;
                    pending_change = true;
                }
                Ok(Err(_)) => return Ok(()),
                Err(_) => {
                    let evt = if pending_removed {
                        WatchEvent::DirectoryRemoved(dir.clone())
                    } else {
                        WatchEvent::DirectoryChanged(dir.clone())
                    };
                    pending_change = false;
                    pending_removed = false;
                    if tx.send(evt).await.is_err() {
                        return Ok(());
                    }
                }
            }
        } else {
            // Periodic check lets cancel propagate even when directory is quiet.
            match tokio::time::timeout(Duration::from_millis(400), async_fd.readable()).await {
                Ok(Ok(mut guard)) => {
                    let removed = drain_inotify(guard.get_inner().as_raw_fd(), &mut buf);
                    guard.clear_ready();
                    pending_change = true;
                    pending_removed |= removed;
                }
                Ok(Err(_)) => return Ok(()),
                Err(_) => continue,
            }
        }
    }
}

fn drain_inotify(fd: RawFd, buf: &mut [u8]) -> bool {
    let mut removed = false;
    let header_size = std::mem::size_of::<libc::inotify_event>();
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        let n = n as usize;
        let mut offset = 0usize;
        while offset + header_size <= n {
            let ev = unsafe { &*(buf.as_ptr().add(offset) as *const libc::inotify_event) };
            if (ev.mask & libc::IN_DELETE_SELF) != 0 {
                removed = true;
            }
            offset += header_size + ev.len as usize;
        }
    }
    removed
}

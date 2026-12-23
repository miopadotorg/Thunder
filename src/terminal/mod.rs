// src/terminal/mod.rs — Native Linux PTY backend (posix_openpt + AsyncFd, zero VTE dependency)
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::io::unix::AsyncFd;

use crate::error::{Result, ThunderError};

#[derive(Debug, Clone)]
pub enum PtyEvent {
    Output(String),
    Exited(i32),
}

struct PtyMasterFd(RawFd);

impl AsRawFd for PtyMasterFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

impl Drop for PtyMasterFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

/// Live pseudo-terminal session attached to an asynchronous Tokio reader task.
pub struct NativePty {
    master_fd: RawFd,
    child_pid: libc::pid_t,
    write_lock: Arc<Mutex<()>>,
}

unsafe impl Send for NativePty {}
unsafe impl Sync for NativePty {}

impl NativePty {
    /// Spawns `shell` in `cwd` attached to a fresh PTY pair.
    /// Streams sanitized UTF-8 output over `tx` without blocking the UI thread.
    pub fn spawn(
        shell: &str,
        cwd: &Path,
        handle: &tokio::runtime::Handle,
        tx: async_channel::Sender<PtyEvent>,
    ) -> Result<Self> {
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master < 0 {
            return Err(ThunderError::Pty(format!(
                "posix_openpt failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        if unsafe { libc::grantpt(master) } != 0 || unsafe { libc::unlockpt(master) } != 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(ThunderError::Pty(format!("grantpt/unlockpt failed: {err}")));
        }

        let mut name_buf = [0 as libc::c_char; 256];
        if unsafe { libc::ptsname_r(master, name_buf.as_mut_ptr(), name_buf.len()) } != 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(ThunderError::Pty(format!("ptsname_r failed: {err}")));
        }

        let shell_c = CString::new(shell)
            .map_err(|e| ThunderError::Pty(format!("Invalid shell path: {e}")))?;
        let cwd_c = CString::new(cwd.as_os_str().as_bytes())
            .map_err(|e| ThunderError::Pty(format!("Invalid cwd path: {e}")))?;
        let term_c = CString::new("TERM=dumb").expect("static cstr");
        let ps1_c = CString::new("PS1=$ ").expect("static cstr");

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(ThunderError::Pty(format!("fork failed: {err}")));
        }

        if pid == 0 {
            // Child process: create session, open slave PTY, wire stdio, exec shell.
            unsafe {
                libc::setsid();
                libc::close(master);
                let slave = libc::open(name_buf.as_ptr(), libc::O_RDWR);
                if slave < 0 {
                    libc::_exit(127);
                }
                libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave, libc::STDIN_FILENO);
                libc::dup2(slave, libc::STDOUT_FILENO);
                libc::dup2(slave, libc::STDERR_FILENO);
                if slave > 2 {
                    libc::close(slave);
                }
                let _ = libc::chdir(cwd_c.as_ptr());
                libc::putenv(term_c.as_ptr() as *mut libc::c_char);
                libc::putenv(ps1_c.as_ptr() as *mut libc::c_char);
                let argv = [shell_c.as_ptr(), std::ptr::null()];
                libc::execvp(shell_c.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }

        // Parent: switch master fd to O_NONBLOCK for AsyncFd integration.
        let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
        if flags >= 0 {
            unsafe { libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }

        let reader_fd = unsafe { libc::dup(master) };
        if reader_fd >= 0 {
            let rflags = unsafe { libc::fcntl(reader_fd, libc::F_GETFL) };
            if rflags >= 0 {
                unsafe { libc::fcntl(reader_fd, libc::F_SETFL, rflags | libc::O_NONBLOCK) };
            }
            let rfd = PtyMasterFd(reader_fd);
            handle.spawn(async move {
                let Ok(async_fd) = AsyncFd::new(rfd) else {
                    let _ = tx.send(PtyEvent::Exited(-1)).await;
                    return;
                };
                let mut buf = [0u8; 4096];
                loop {
                    let mut guard = match async_fd.readable().await {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    let n = unsafe {
                        libc::read(
                            guard.get_inner().as_raw_fd(),
                            buf.as_mut_ptr().cast(),
                            buf.len(),
                        )
                    };
                    if n > 0 {
                        let raw = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
                        let clean = strip_ansi_sequences(&raw).replace('\r', "");
                        if !clean.is_empty() && tx.send(PtyEvent::Output(clean)).await.is_err() {
                            break;
                        }
                        guard.clear_ready();
                    } else if n == 0 {
                        break;
                    } else {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::WouldBlock {
                            guard.clear_ready();
                        } else {
                            // EIO indicates slave PTY closed.
                            break;
                        }
                    }
                }
                let mut status: libc::c_int = 0;
                unsafe {
                    libc::waitpid(pid, &mut status, libc::WNOHANG);
                }
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    0
                };
                let _ = tx.send(PtyEvent::Exited(code)).await;
            });
        }

        let pty = Self {
            master_fd: master,
            child_pid: pid,
            write_lock: Arc::new(Mutex::new(())),
        };
        let _ = pty.resize(24, 100);
        Ok(pty)
    }

    pub fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let _guard = self.write_lock.lock();
        let mut written = 0usize;
        while written < data.len() {
            let n = unsafe {
                libc::write(
                    self.master_fd,
                    data[written..].as_ptr().cast(),
                    data.len() - written,
                )
            };
            if n > 0 {
                written += n as usize;
            } else if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted
                {
                    std::thread::yield_now();
                    continue;
                }
                return Err(ThunderError::Pty(format!("PTY write failed: {err}")));
            } else {
                break;
            }
        }
        Ok(())
    }

    pub fn send_command(&self, cmd: &str) -> Result<()> {
        let mut payload = cmd.as_bytes().to_vec();
        if !payload.ends_with(b"\n") {
            payload.push(b'\n');
        }
        self.write_bytes(&payload)
    }

    pub fn cd_to(&self, dir: &Path) -> Result<()> {
        let dir_str = dir.to_string_lossy();
        let quoted = shlex::try_quote(&dir_str)
            .map_err(|e| ThunderError::ShellQuote(e.to_string()))?;
        self.send_command(&format!("cd {quoted}"))
    }

    pub fn send_ctrl_c(&self) -> Result<()> {
        self.write_bytes(&[0x03])
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master_fd, libc::TIOCSWINSZ as _, &ws) };
        if rc != 0 {
            return Err(ThunderError::Pty(format!(
                "TIOCSWINSZ failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}

impl Drop for NativePty {
    fn drop(&mut self) {
        if self.child_pid > 0 {
            unsafe {
                libc::kill(self.child_pid, libc::SIGHUP);
                let mut status: libc::c_int = 0;
                libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
            }
        }
        if self.master_fd >= 0 {
            unsafe {
                libc::close(self.master_fd);
            }
        }
    }
}

/// Strips ANSI CSI (`\x1b[...X`) and OSC (`\x1b]...BEL|ST`) control sequences
/// so output renders cleanly in a native `GtkTextView` without raw escape garbage.
pub fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\x08' && c != '\x07' {
            out.push(c);
        }
    }
    out
}

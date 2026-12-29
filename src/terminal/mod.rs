// src/terminal/mod.rs — Native Linux PTY backend (openpty + AsyncFd, zero VTE dependency)
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::sync::{mpsc, oneshot};

use crate::error::{Result, ThunderError};

#[derive(Debug, Clone)]
pub enum PtyEvent {
    /// Readable text. It can still hold `\r` (back to the start of the line) and `\x08`
    /// (back one character), which programs use to redraw progress bars and typed text.
    Output(String),
    Exited(i32),
}

/// A shell running in a pseudo-terminal. Dropping it closes the shell.
pub struct NativePty {
    master: Arc<AsyncFd<OwnedFd>>,
    pid: libc::pid_t,
    input: mpsc::UnboundedSender<Vec<u8>>,
    _stop: oneshot::Sender<()>,
}

fn pty_err(what: &str, e: impl std::fmt::Display) -> ThunderError {
    ThunderError::Pty(format!("{what}: {e}"))
}

fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty fills in both descriptors on success; the optional arguments are null.
    unsafe {
        let null = std::ptr::null_mut;
        if libc::openpty(&mut master, &mut slave, null(), std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let pair = (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave));
        // Other programs started by Thunder must not inherit the terminal.
        for fd in [master, slave] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let flags = libc::fcntl(master, libc::F_GETFL);
        if libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pair)
    }
}

fn read_fd(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is valid for `buf.len()` bytes and `fd` is open.
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
}

fn write_fd(fd: &OwnedFd, data: &[u8]) -> io::Result<usize> {
    // SAFETY: `data` is valid for `data.len()` bytes and `fd` is open.
    let n = unsafe { libc::write(fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
}

impl NativePty {
    /// Starts `shell` in `cwd` and streams what it prints over `tx`.
    pub fn spawn(
        shell: &str,
        cwd: &Path,
        handle: &tokio::runtime::Handle,
        tx: async_channel::Sender<PtyEvent>,
    ) -> Result<Self> {
        let _in_runtime = handle.enter();
        let (master, slave) = open_pty().map_err(|e| pty_err("Could not open a terminal", e))?;
        let stdio = || slave.try_clone().map(Stdio::from).map_err(|e| pty_err("Could not open a terminal", e));

        let mut cmd = tokio::process::Command::new(shell);
        cmd.env("TERM", "dumb").env("PS1", "$ ");
        cmd.stdin(stdio()?).stdout(stdio()?).stderr(stdio()?);
        if cwd.is_dir() {
            cmd.current_dir(cwd);
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| pty_err(&format!("Could not start {shell}"), e))?;
        // The command keeps copies of our side of the terminal, which would hold it open.
        drop(cmd);
        drop(slave);
        let pid = child.id().map_or(-1, |p| p as libc::pid_t);

        let interest = Interest::READABLE | Interest::WRITABLE;
        // SAFETY: `OwnedFd` keeps the descriptor open and unchanged for as long as it lives.
        let master = unsafe { AsyncFd::register_with_interest(master, interest) }
            .map_err(|e| pty_err("Could not watch the terminal", io::Error::from(e)))?;
        let master = Arc::new(master);

        let (input, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let writer = master.clone();
        handle.spawn(async move {
            while let Some(data) = input_rx.recv().await {
                let mut rest = &data[..];
                while !rest.is_empty() {
                    let Ok(mut guard) = writer.writable().await else { return };
                    match guard.try_io(|fd| write_fd(fd.get_ref(), rest)) {
                        Ok(Ok(n)) => rest = &rest[n..],
                        Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                        Ok(Err(_)) => return,
                        Err(_would_block) => {}
                    }
                }
            }
        });

        let reader = master.clone();
        let output = tx.clone();
        let mut reading = handle.spawn(async move {
            let mut cleaner = OutputCleaner::default();
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                let Ok(mut guard) = reader.readable().await else { return };
                match guard.try_io(|fd| read_fd(fd.get_ref(), &mut buf)) {
                    Ok(Ok(0)) => return,
                    Ok(Ok(n)) => {
                        let text = cleaner.push(&buf[..n]);
                        if !text.is_empty() && output.send(PtyEvent::Output(text)).await.is_err() {
                            return;
                        }
                    }
                    Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                    // EIO: every program using the terminal is gone.
                    Ok(Err(_)) => return,
                    Err(_would_block) => {}
                }
            }
        });

        let (stop, mut stopped) = oneshot::channel::<()>();
        handle.spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = &mut stopped => {
                    // The process has not been waited for, so its id still belongs to it.
                    // SAFETY: plain signal to the shell's own process group.
                    unsafe { libc::kill(-pid, libc::SIGHUP) };
                    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                        Ok(status) => status,
                        Err(_) => {
                            let _ = child.start_kill();
                            child.wait().await
                        }
                    }
                }
            };
            // Show the last output, but do not wait for programs left running in the background.
            let _ = tokio::time::timeout(Duration::from_millis(300), &mut reading).await;
            reading.abort();
            let code = status.map_or(-1, |s| {
                use std::os::unix::process::ExitStatusExt;
                s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
            });
            let _ = tx.send(PtyEvent::Exited(code)).await;
        });

        let pty = Self { master, pid, input, _stop: stop };
        let _ = pty.resize(24, 100);
        Ok(pty)
    }

    /// Queues `data` for the shell. Never waits, even when the program does not read.
    pub fn write_bytes(&self, data: &[u8]) -> Result<()> {
        self.input.send(data.to_vec()).map_err(|_| ThunderError::Pty("The shell has exited".into()))
    }

    pub fn send_command(&self, cmd: &str) -> Result<()> {
        let mut payload = cmd.as_bytes().to_vec();
        if !payload.ends_with(b"\n") {
            payload.push(b'\n');
        }
        self.write_bytes(&payload)
    }

    /// Changes the shell's folder, unless another program is running in the terminal.
    pub fn cd_to(&self, dir: &Path) -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        if !self.is_idle() {
            return Err(ThunderError::Pty("A program is still running in the terminal".into()));
        }
        let quoted = shlex::bytes::try_quote(dir.as_os_str().as_bytes())
            .map_err(|e| ThunderError::ShellQuote(e.to_string()))?;
        // Ctrl+U first: drop whatever is typed but not sent.
        self.write_bytes(&[b"\x15 cd -- ", &quoted[..], b"\n"].concat())
    }

    pub fn send_ctrl_c(&self) -> Result<()> {
        self.write_bytes(&[0x03])
    }

    /// True when the shell itself is waiting, rather than a program started from it.
    pub fn is_idle(&self) -> bool {
        // SAFETY: the descriptor is open for as long as `self` lives.
        unsafe { libc::tcgetpgrp(self.master.get_ref().as_raw_fd()) == self.pid }
    }

    /// True when a program asks for a password, so typed text should be hidden.
    pub fn wants_password(&self) -> bool {
        // SAFETY: `termios` is plain data that tcgetattr fills in.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            libc::tcgetattr(self.master.get_ref().as_raw_fd(), &mut t) == 0
                && t.c_lflag & libc::ICANON != 0
                && t.c_lflag & libc::ECHO == 0
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: TIOCSWINSZ reads one `winsize`.
        if unsafe { libc::ioctl(self.master.get_ref().as_raw_fd(), libc::TIOCSWINSZ as _, &ws) } != 0 {
            return Err(pty_err("Could not resize the terminal", io::Error::last_os_error()));
        }
        Ok(())
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Escape {
    #[default]
    None,
    Started,
    /// `ESC (`, `ESC #` and similar: one more character follows.
    OneMore,
    Csi,
    Osc,
    OscEscape,
}

/// In cleaned output: the rest of the line is erased.
pub const ERASE_LINE: char = '\x0b';
/// In cleaned output: everything shown is erased.
pub const CLEAR_SCREEN: char = '\x0c';

/// Turns raw terminal output into text. Characters and escape sequences may be split between
/// two reads, so it remembers where the last one stopped.
#[derive(Default)]
pub struct OutputCleaner {
    partial: Vec<u8>,
    escape: Escape,
    /// What came between `ESC [` and the letter that says what to do.
    params: String,
    carriage_return: bool,
}

impl OutputCleaner {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.partial.extend_from_slice(bytes);
        let bytes = std::mem::take(&mut self.partial);
        let mut text = String::with_capacity(bytes.len());
        let mut chunks = bytes.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            text.push_str(chunk.valid());
            let bad = chunk.invalid();
            if bad.is_empty() {
                continue;
            }
            // `from_utf8` reports no error length only when the input ends too early.
            let cut_off = chunks.peek().is_none()
                && std::str::from_utf8(bad).is_err_and(|e| e.error_len().is_none());
            if cut_off {
                self.partial = bad.to_vec();
            } else {
                text.push(char::REPLACEMENT_CHARACTER);
            }
        }
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            self.feed(c, &mut out);
        }
        out
    }

    fn feed(&mut self, c: char, out: &mut String) {
        self.escape = match (self.escape, c) {
            (Escape::Osc, '\x07') | (Escape::OscEscape, '\\') => Escape::None,
            (Escape::Osc | Escape::OscEscape, '\x1b') => Escape::OscEscape,
            (Escape::Osc | Escape::OscEscape, _) => Escape::Osc,
            (_, '\x1b') => Escape::Started,
            (Escape::Started, '[') => {
                self.params.clear();
                Escape::Csi
            }
            (Escape::Started, ']' | 'P' | '_' | '^' | 'X') => Escape::Osc,
            (Escape::Started, ' '..='/') => Escape::OneMore,
            (Escape::Started | Escape::OneMore, _) => Escape::None,
            (Escape::Csi, 'K' | 'J') => {
                match (c, self.params.as_str()) {
                    ('K', "" | "0" | "2") => {
                        if std::mem::take(&mut self.carriage_return) {
                            out.push('\r');
                        }
                        out.push(ERASE_LINE);
                    }
                    ('J', "2" | "3") => out.push(CLEAR_SCREEN),
                    _ => {}
                }
                Escape::None
            }
            (Escape::Csi, '@'..='~') => Escape::None,
            (Escape::Csi, _) => {
                if self.params.len() < 32 {
                    self.params.push(c);
                }
                Escape::Csi
            }
            (Escape::None, _) => {
                if c == '\r' {
                    // Wait for what follows: with a line feed it is just a normal line end.
                    self.carriage_return = true;
                    return;
                }
                if std::mem::take(&mut self.carriage_return) && c != '\n' {
                    out.push('\r');
                }
                if !c.is_control() || matches!(c, '\n' | '\t' | '\x08') {
                    out.push(c);
                }
                Escape::None
            }
        };
    }
}

/// Removes escape sequences and other control characters from `input`.
pub fn strip_ansi_sequences(input: &str) -> String {
    let mut text = OutputCleaner::default().push(input.as_bytes());
    text.retain(|c| !matches!(c, '\r' | '\x08' | ERASE_LINE | CLEAR_SCREEN));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_split_anywhere_reads_the_same() {
        let raw = "caf\u{e9} \x1b[31mred\x1b[0m\r\n\x1b]0;title\x07do\u{1f980}ne\r\n10%\r\x1b[K20%\x1b(B!".as_bytes();
        let want = "caf\u{e9} red\ndo\u{1f980}ne\n10%\r\x0b20%!";
        for cut in 0..=raw.len() {
            let mut c = OutputCleaner::default();
            let got = c.push(&raw[..cut]) + &c.push(&raw[cut..]);
            assert_eq!(got, want, "cut at {cut}");
        }
    }

    #[test]
    fn invalid_bytes_do_not_stop_the_output() {
        let mut c = OutputCleaner::default();
        assert_eq!(c.push(b"a\xffb"), "a\u{fffd}b");
        assert_eq!(strip_ansi_sequences("a\x08b\x1b[1;2Hc"), "abc");
    }
}

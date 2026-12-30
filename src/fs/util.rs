// src/fs/util.rs — Low-level file primitives shared by the ops engine, trash, undo and renamer.
// Everything here is blocking and must run off the GTK thread. The two rules every caller relies on:
// nothing replaces an existing file unless asked to, and data is only visible once it is complete.
use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Result, ThunderError};

const CHUNK: usize = 4 * 1024 * 1024;
const FICLONE: libc::c_ulong = 0x4004_9409;

fn cstr(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn check(ret: libc::c_int) -> io::Result<()> {
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// True when something (including a dangling symlink) already uses this path.
pub fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Renames without ever replacing `to`; fails with `AlreadyExists` instead.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let (f, t) = (cstr(from)?, cstr(to)?);
    let ret = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if ret == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // Old kernels and some FUSE/network filesystems do not know the flag.
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => {
            if exists(to) {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
            std::fs::rename(from, to)
        }
        _ => Err(err),
    }
}

/// Renames one entry without clobbering. Goes through a temporary name when only the letter case
/// changes, because case-insensitive filesystems report the old name as an existing target.
pub fn rename_entry(from: &Path, to: &Path) -> Result<()> {
    let case_only = from.parent() == to.parent()
        && match (from.file_name(), to.file_name()) {
            (Some(a), Some(b)) => {
                a != b && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
            }
            _ => false,
        };
    if !case_only {
        return rename_noreplace(from, to).map_err(|e| io_for_rename(from, to, e));
    }
    let tmp = temp_sibling(from);
    rename_noreplace(from, &tmp).map_err(|e| ThunderError::from_io(from, e))?;
    if let Err(e) = rename_noreplace(&tmp, to) {
        let _ = rename_noreplace(&tmp, from);
        return Err(io_for_rename(from, to, e));
    }
    Ok(())
}

pub fn io_for_rename(from: &Path, to: &Path, e: io::Error) -> ThunderError {
    match e.kind() {
        io::ErrorKind::AlreadyExists => ThunderError::AlreadyExists(to.to_path_buf()),
        io::ErrorKind::NotFound if exists(from) => {
            ThunderError::NotFound(to.parent().unwrap_or(to).to_path_buf())
        }
        _ => ThunderError::from_io(from, e),
    }
}

/// A hidden, unused name next to `path` for data that is still being written.
pub fn temp_sibling(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let p = parent.join(format!(".thunder-{}-{n}.part", std::process::id()));
        if !exists(&p) {
            return p;
        }
    }
}

/// Splits a file name into stem and extension, keeping `.tar.gz` style double extensions together
/// and treating dotfiles as having no extension.
pub fn split_name(name: &OsStr, is_dir: bool) -> (OsString, OsString) {
    let b = name.as_bytes();
    let whole = || (name.to_os_string(), OsString::new());
    if is_dir {
        return whole();
    }
    let Some(dot) = b.iter().rposition(|c| *c == b'.') else {
        return whole();
    };
    if dot == 0 || dot + 1 == b.len() || b[..dot].iter().all(|c| *c == b'.') {
        return whole();
    }
    let mut cut = dot;
    if let Some(prev) = b[..dot].iter().rposition(|c| *c == b'.') {
        if prev > 0 && b[prev + 1..dot].eq_ignore_ascii_case(b"tar") {
            cut = prev;
        }
    }
    (
        OsString::from_vec(b[..cut].to_vec()),
        OsString::from_vec(b[cut + 1..].to_vec()),
    )
}

/// First free `name (copy N).ext` next to `path`.
pub fn unique_copy_path(path: &Path, is_dir: bool) -> PathBuf {
    numbered_path(path, is_dir, |stem, n| {
        let mut s = strip_copy_suffix(stem).to_vec();
        s.extend_from_slice(format!(" (copy {n})").as_bytes());
        s
    })
}

/// First free `name (N).ext` next to `path`, or `path` itself when it is unused.
pub fn unique_path(path: &Path, is_dir: bool) -> PathBuf {
    if !exists(path) {
        return path.to_path_buf();
    }
    numbered_path(path, is_dir, |stem, n| {
        let mut s = stem.to_vec();
        s.extend_from_slice(format!(" ({n})").as_bytes());
        s
    })
}

fn numbered_path(path: &Path, is_dir: bool, make: impl Fn(&[u8], u32) -> Vec<u8>) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let (stem, ext) = split_name(path.file_name().unwrap_or(OsStr::new("copy")), is_dir);
    let mut n = 1u32;
    loop {
        let mut name = make(stem.as_bytes(), n);
        if !ext.is_empty() {
            name.push(b'.');
            name.extend_from_slice(ext.as_bytes());
        }
        let p = parent.join(OsStr::from_bytes(&name));
        if !exists(&p) {
            return p;
        }
        n += 1;
    }
}

/// `photo (copy 3)` → `photo`, so copies of copies count up instead of nesting.
fn strip_copy_suffix(stem: &[u8]) -> &[u8] {
    let Some(body) = stem.strip_suffix(b")") else {
        return stem;
    };
    let digits = body.iter().rev().take_while(|c| c.is_ascii_digit()).count();
    match body[..body.len() - digits].strip_suffix(b" (copy ") {
        Some(base) if digits > 0 && !base.is_empty() => base,
        _ => stem,
    }
}

/// Resolves the containing directory but not the last component, so links compare as links.
pub fn resolve_parent(p: &Path) -> PathBuf {
    match (p.parent(), p.file_name()) {
        (Some(d), Some(n)) => std::fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()).join(n),
        _ => p.to_path_buf(),
    }
}

/// True when `dir` is `src` itself or lies below it.
pub fn is_same_or_inside(dir: &Path, src: &Path) -> bool {
    let d = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    d.starts_with(resolve_parent(src))
}

/// Called with the number of bytes just written; returning false stops the copy.
pub type ByteHook<'a> = &'a mut dyn FnMut(u64) -> bool;

/// Copies one regular file to `dst` through a temporary sibling. `dst` only changes once the copy
/// is complete, and an existing `dst` is only replaced when `replace` is set.
pub fn copy_regular(src: &Path, dst: &Path, replace: bool, hook: ByteHook) -> Result<()> {
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)
        .map_err(|e| ThunderError::from_io(src, e))?;
    let meta = input.metadata().map_err(|e| ThunderError::from_io(src, e))?;
    if !meta.is_file() {
        return Err(ThunderError::Op(format!("{} is not a regular file", src.display())));
    }

    let tmp = temp_sibling(dst);
    let mut output = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| ThunderError::from_io(dst, e))?;

    let res = copy_data(&mut input, &mut output, meta.len(), hook).map_err(|e| match e.kind() {
        io::ErrorKind::Interrupted => ThunderError::Cancelled,
        _ => ThunderError::from_io(dst, e),
    });
    let res = res.and_then(|()| {
        copy_metadata(src, &tmp, &meta);
        drop(output);
        if replace {
            std::fs::rename(&tmp, dst).map_err(|e| ThunderError::from_io(dst, e))
        } else {
            rename_noreplace(&tmp, dst).map_err(|e| ThunderError::from_io(dst, e))
        }
    });
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn copy_data(src: &mut File, dst: &mut File, len: u64, hook: ByteHook) -> io::Result<()> {
    let stop = || io::Error::from(io::ErrorKind::Interrupted);
    let (sfd, dfd) = (src.as_raw_fd(), dst.as_raw_fd());

    // Btrfs, XFS and bcachefs can share the blocks instead of copying them.
    if len > 0 && unsafe { libc::ioctl(dfd, FICLONE as _, sfd) } == 0 {
        return if hook(len) { Ok(()) } else { Err(stop()) };
    }

    let mut pos: u64 = 0;
    let mut in_kernel = true;
    let mut buf = Vec::new();
    while pos < len {
        // Skip holes so sparse disk images stay sparse.
        let data = unsafe { libc::lseek(sfd, pos as libc::off_t, libc::SEEK_DATA) };
        let (start, end) = if data >= 0 {
            let hole = unsafe { libc::lseek(sfd, data, libc::SEEK_HOLE) };
            (data as u64, if hole > data { (hole as u64).min(len) } else { len })
        } else if io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
            (len, len)
        } else {
            (pos, len)
        };
        if start > pos && !hook(start.min(len) - pos) {
            return Err(stop());
        }
        pos = start;
        while pos < end {
            let want = ((end - pos) as usize).min(CHUNK);
            let n = if in_kernel {
                let (mut i, mut o) = (pos as libc::loff_t, pos as libc::loff_t);
                let n = unsafe { libc::copy_file_range(sfd, &mut i, dfd, &mut o, want, 0) };
                if n <= 0 {
                    in_kernel = false;
                    continue;
                }
                n as usize
            } else {
                use std::os::unix::fs::FileExt;
                buf.resize(want.min(1024 * 1024), 0);
                let n = match src.read_at(&mut buf, pos) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    r => r?,
                };
                if n == 0 {
                    // The file shrank while being read.
                    dst.set_len(pos)?;
                    return Ok(());
                }
                write_all_at(dst, &buf[..n], pos)?;
                n
            };
            pos += n as u64;
            if !hook(n as u64) {
                return Err(stop());
            }
        }
    }

    // Anything past the size we were told: files still growing, and /proc files that claim 0 bytes.
    use std::io::{Seek, SeekFrom};
    src.seek(SeekFrom::Start(pos))?;
    dst.set_len(pos)?;
    dst.seek(SeekFrom::Start(pos))?;
    if len == 0 {
        buf.resize(64 * 1024, 0);
        loop {
            let n = match src.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => break,
                r => r?,
            };
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
            if !hook(n as u64) {
                return Err(stop());
            }
        }
    }
    Ok(())
}

fn write_all_at(f: &File, mut data: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !data.is_empty() {
        match f.write_at(data, off) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                data = &data[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Best-effort copy of extended attributes, ownership, mode and timestamps (never follows links).
pub fn copy_metadata(src: &Path, dst: &Path, meta: &Metadata) {
    copy_xattrs(src, dst);
    let Ok(d) = cstr(dst) else { return };
    let is_link = meta.file_type().is_symlink();
    // Only root can give files away; for everyone else the kernel refuses and the copy is theirs.
    let owned = unsafe { libc::lchown(d.as_ptr(), meta.uid(), meta.gid()) } == 0;
    if !is_link {
        let keep = if owned { 0o7777 } else { 0o1777 };
        let _ = std::fs::set_permissions(dst, std::fs::Permissions::from_mode(meta.mode() & keep));
    }
    let times = [
        libc::timespec { tv_sec: meta.atime(), tv_nsec: meta.atime_nsec() as _ },
        libc::timespec { tv_sec: meta.mtime(), tv_nsec: meta.mtime_nsec() as _ },
    ];
    unsafe {
        libc::utimensat(libc::AT_FDCWD, d.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)
    };
}

fn copy_xattrs(src: &Path, dst: &Path) {
    let (Ok(s), Ok(d)) = (cstr(src), cstr(dst)) else { return };
    let need = unsafe { libc::llistxattr(s.as_ptr(), std::ptr::null_mut(), 0) };
    if need <= 0 {
        return;
    }
    let mut list = vec![0u8; need as usize];
    let got = unsafe { libc::llistxattr(s.as_ptr(), list.as_mut_ptr() as *mut _, list.len()) };
    if got <= 0 {
        return;
    }
    for raw in list[..got as usize].split(|b| *b == 0) {
        if !(raw.starts_with(b"user.") || raw.starts_with(b"system.posix_acl_")) {
            continue;
        }
        let Ok(name) = CString::new(raw) else { continue };
        unsafe {
            let n = libc::lgetxattr(s.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0);
            if n < 0 {
                continue;
            }
            let mut val = vec![0u8; n as usize];
            let n = libc::lgetxattr(s.as_ptr(), name.as_ptr(), val.as_mut_ptr() as *mut _, val.len());
            if n >= 0 {
                libc::lsetxattr(d.as_ptr(), name.as_ptr(), val.as_ptr() as *const _, n as usize, 0);
            }
        }
    }
}

/// Copies a symlink, FIFO or device node to an unused path.
pub fn copy_special(src: &Path, dst: &Path, meta: &Metadata) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = std::fs::read_link(src).map_err(|e| ThunderError::from_io(src, e))?;
        std::os::unix::fs::symlink(target, dst).map_err(|e| ThunderError::from_io(dst, e))?;
    } else if ft.is_socket() {
        return Err(ThunderError::Op(format!("{} is a socket and cannot be copied", src.display())));
    } else {
        let d = cstr(dst).map_err(|e| ThunderError::from_io(dst, e))?;
        check(unsafe { libc::mknod(d.as_ptr(), meta.mode(), meta.rdev()) })
            .map_err(|e| ThunderError::from_io(dst, e))?;
    }
    copy_metadata(src, dst, meta);
    Ok(())
}

/// Copies a whole tree to an unused path. Used by undo/redo and the trash, where no prompts are
/// possible; a failed copy removes what it had written so far.
pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    if exists(dst) {
        return Err(ThunderError::AlreadyExists(dst.to_path_buf()));
    }
    let res = copy_tree_inner(src, dst);
    if matches!(&res, Err(e) if !matches!(e, ThunderError::AlreadyExists(p) if p == dst)) {
        let _ = remove_tree(dst, &mut |_| true);
    }
    res
}

fn copy_tree_inner(src: &Path, dst: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(src).map_err(|e| ThunderError::from_io(src, e))?;
    if meta.is_file() {
        return copy_regular(src, dst, false, &mut |_| true);
    }
    if !meta.is_dir() {
        return copy_special(src, dst, &meta);
    }
    create_private_dir(dst)?;
    for child in list_names(src)? {
        copy_tree_inner(&src.join(&child), &dst.join(&child))?;
    }
    copy_metadata(src, dst, &meta);
    Ok(())
}

/// Creates one directory that only the owner can enter; `copy_metadata` widens it when done.
pub fn create_private_dir(dst: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dst)
        .map_err(|e| ThunderError::from_io(dst, e))
}

pub fn list_names(dir: &Path) -> Result<Vec<OsString>> {
    let rd = std::fs::read_dir(dir).map_err(|e| ThunderError::from_io(dir, e))?;
    let mut v = Vec::new();
    for e in rd {
        v.push(e.map_err(|e| ThunderError::from_io(dir, e))?.file_name());
    }
    v.sort();
    Ok(v)
}

/// Moves to an unused path, copying and then deleting when the target is on another filesystem.
pub fn move_noreplace(from: &Path, to: &Path) -> Result<()> {
    match rename_noreplace(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy_tree(from, to)?;
            sync_filesystem(to);
            remove_tree(from, &mut |_| true)
        }
        Err(e) => Err(io_for_rename(from, to, e)),
    }
}

/// Moves `from` to `to`, merging into an existing directory but never replacing a file.
pub fn move_merge(from: &Path, to: &Path) -> Result<()> {
    let is_dir = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false);
    if !(is_dir(from) && is_dir(to)) {
        return move_noreplace(from, to);
    }
    for child in list_names(from)? {
        move_merge(&from.join(&child), &to.join(&child))?;
    }
    std::fs::remove_dir(from).map_err(|e| ThunderError::from_io(from, e))
}

/// Flushes the filesystem holding `path`, so a move never deletes the only copy on stable storage.
pub fn sync_filesystem(path: &Path) {
    let opened = File::open(path).or_else(|_| File::open(path.parent().unwrap_or(Path::new("/"))));
    if let Ok(f) = opened {
        unsafe { libc::syncfs(f.as_raw_fd()) };
    }
}

/// Deletes a file or a whole tree. Each directory is held open while it is emptied, so swapping a
/// folder for a symlink half-way cannot redirect the deletion elsewhere. `step` runs before every
/// item and can stop the work by returning false.
pub fn remove_tree(path: &Path, step: &mut dyn FnMut(&Path) -> bool) -> Result<()> {
    remove_inner(path, path, step)
}

fn remove_inner(real: &Path, shown: &Path, step: &mut dyn FnMut(&Path) -> bool) -> Result<()> {
    if !step(shown) {
        return Err(ThunderError::Cancelled);
    }
    let fail = |e| ThunderError::from_io(shown, e);
    let meta = std::fs::symlink_metadata(real).map_err(fail)?;
    if !meta.is_dir() {
        return std::fs::remove_file(real).map_err(fail);
    }
    {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(real)
            .map_err(fail)?;
        let via_fd = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let base = if via_fd.exists() { via_fd.as_path() } else { real };
        for child in list_names(base).map_err(|e| match e {
            ThunderError::PermissionDenied(_) => ThunderError::PermissionDenied(shown.into()),
            e => e,
        })? {
            remove_inner(&base.join(&child), &shown.join(&child), step)?;
        }
    }
    std::fs::remove_dir(real).map_err(fail)
}

/// Sets the modification time of an open file; failing to do so is not worth an error.
pub fn set_mtime(f: &File, secs: i64) {
    let at = std::time::Duration::from_secs(secs.unsigned_abs());
    let t = if secs < 0 {
        std::time::UNIX_EPOCH.checked_sub(at)
    } else {
        std::time::UNIX_EPOCH.checked_add(at)
    };
    if let Some(t) = t {
        let _ = f.set_modified(t);
    }
}

/// Everything at and below `path`. No link is followed, not even `path` itself.
pub fn walk(path: &Path) -> walkdir::WalkDir {
    walkdir::WalkDir::new(path).follow_links(false).follow_root_links(false)
}

/// Total number of non-directory items and their size below `path`.
pub fn measure(path: &Path, keep_going: &dyn Fn() -> bool) -> (usize, u64) {
    let (mut files, mut bytes) = (0usize, 0u64);
    for e in walk(path).into_iter().flatten() {
        if !keep_going() {
            break;
        }
        if !e.file_type().is_dir() {
            files += 1;
            if e.file_type().is_file() {
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (files, bytes)
}

/// Bytes an unprivileged user can still write on the filesystem holding `dir`.
pub fn free_space(dir: &Path) -> Option<u64> {
    let c = cstr(dir).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    check(unsafe { libc::statvfs(c.as_ptr(), &mut st) }).ok()?;
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

/// The name of `path` for messages and titles.
pub fn display_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

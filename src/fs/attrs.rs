// src/fs/attrs.rs — Owner, dates and permissions of files, for the properties dialog
use std::ffi::CStr;
use std::fs::Permissions;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::error::{Result, ThunderError};

#[derive(Debug, Clone, Default)]
pub struct Attributes {
    pub owner: String,
    pub group: String,
    pub modified: i64,
    pub accessed: i64,
    /// Not every filesystem knows it.
    pub created: Option<i64>,
    pub mode: u32,
    /// Whether the current user may change the permissions.
    pub may_change: bool,
}

pub fn read_attributes(path: &Path) -> Result<Attributes> {
    let m = std::fs::symlink_metadata(path).map_err(|e| ThunderError::from_io(path, e))?;
    let created = m.created().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64);
    let me = unsafe { libc::geteuid() };
    Ok(Attributes {
        owner: user_name(m.uid()),
        group: group_name(m.gid()),
        modified: m.mtime(),
        accessed: m.atime(),
        created,
        mode: m.mode(),
        // Links have no permissions of their own.
        may_change: !m.is_symlink() && (me == 0 || me == m.uid()),
    })
}

/// Calls a `get…_r` function with a growing buffer and reads the name it found.
fn lookup(id: u32, get: impl Fn(&mut [libc::c_char]) -> std::result::Result<Option<String>, i32>) -> String {
    let mut buf = vec![0 as libc::c_char; 1024];
    loop {
        match get(&mut buf) {
            Ok(Some(name)) => return name,
            Err(libc::ERANGE) if buf.len() < 1 << 20 => buf = vec![0; buf.len() * 4],
            _ => return id.to_string(),
        }
    }
}

fn user_name(uid: u32) -> String {
    lookup(uid, |buf| unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        match libc::getpwuid_r(uid, &mut entry, buf.as_mut_ptr(), buf.len(), &mut found) {
            0 if found.is_null() => Ok(None),
            0 => Ok(Some(CStr::from_ptr(entry.pw_name).to_string_lossy().into_owned())),
            e => Err(e),
        }
    })
}

fn group_name(gid: u32) -> String {
    lookup(gid, |buf| unsafe {
        let mut entry: libc::group = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        match libc::getgrgid_r(gid, &mut entry, buf.as_mut_ptr(), buf.len(), &mut found) {
            0 if found.is_null() => Ok(None),
            0 => Ok(Some(CStr::from_ptr(entry.gr_name).to_string_lossy().into_owned())),
            e => Err(e),
        }
    })
}

/// A change of permission bits: those in `mask` are set to their value in `bits`, all others
/// stay as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeChange {
    pub mask: u32,
    pub bits: u32,
}

impl ModeChange {
    fn apply(self, old: u32) -> u32 {
        (old & 0o7777 & !self.mask) | (self.bits & self.mask & 0o7777)
    }
}

/// Changes the permissions of `path`. With `recursive`, everything inside a folder changes too;
/// there, plain files do not become executable just because folders need that bit to be opened.
/// Links are left alone. Returns how many items could not be changed, and the first reason.
pub fn change_mode(path: &Path, change: ModeChange, recursive: bool) -> (usize, Option<ThunderError>) {
    let mut failed = 0;
    let mut first = None;
    let mut fail = |p: &Path, e: std::io::Error| {
        failed += 1;
        first.get_or_insert_with(|| ThunderError::from_io(p, e));
    };
    let set = |p: &Path, m: &std::fs::Metadata, change: ModeChange| {
        let new = change.apply(m.mode());
        if new == m.mode() & 0o7777 { Ok(()) } else { std::fs::set_permissions(p, Permissions::from_mode(new)) }
    };
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_symlink() => return (0, None),
        Ok(m) => m,
        Err(e) => {
            fail(path, e);
            return (failed, first);
        }
    };
    if !recursive || !meta.is_dir() {
        if let Err(e) = set(path, &meta, change) {
            fail(path, e);
        }
        return (failed, first);
    }
    // Folders come after what is inside them, in case the change takes away the access to them.
    // To get in where the change adds access, each folder's owner bits are widened first.
    fn walk(
        dir: &Path,
        meta: &std::fs::Metadata,
        change: ModeChange,
        set: &dyn Fn(&Path, &std::fs::Metadata, ModeChange) -> std::io::Result<()>,
        fail: &mut dyn FnMut(&Path, std::io::Error),
    ) {
        let need = 0o700;
        let gains = change.mask & change.bits & need;
        if meta.mode() & need != need && gains != 0 {
            let _ = std::fs::set_permissions(dir, Permissions::from_mode((meta.mode() & 0o7777) | gains));
        }
        match std::fs::read_dir(dir) {
            Err(e) => fail(dir, e),
            Ok(entries) => {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let Ok(m) = entry.metadata() else { continue };
                    if m.is_symlink() {
                        continue;
                    }
                    if m.is_dir() {
                        walk(&p, &m, change, set, fail);
                        continue;
                    }
                    let executable = m.mode() & 0o111 != 0;
                    let change = if executable { change } else { ModeChange { mask: change.mask & !0o111, ..change } };
                    if let Err(e) = set(&p, &m, change) {
                        fail(&p, e);
                    }
                }
            }
        }
        let now = std::fs::symlink_metadata(dir);
        if let Err(e) = now.and_then(|m| set(dir, &m, change)) {
            fail(dir, e);
        }
    }
    walk(path, &meta, change, &set, &mut fail);
    (failed, first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(p: &Path) -> u32 {
        std::fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    #[test]
    fn permissions_change_inside_folders_without_making_files_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("top");
        std::fs::create_dir_all(top.join("sub")).unwrap();
        for (name, m) in [("sub/plain", 0o600), ("script", 0o4700)] {
            std::fs::write(top.join(name), "x").unwrap();
            std::fs::set_permissions(top.join(name), Permissions::from_mode(m)).unwrap();
        }
        std::fs::write(tmp.path().join("outside"), "x").unwrap();
        std::fs::set_permissions(tmp.path().join("outside"), Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside"), top.join("link")).unwrap();
        std::fs::set_permissions(top.join("sub"), Permissions::from_mode(0o700)).unwrap();

        let change = ModeChange { mask: 0o055, bits: 0o055 };
        assert!(change_mode(&top, change, true).1.is_none());
        assert_eq!(mode(&top.join("sub")), 0o755);
        assert_eq!(mode(&top.join("sub/plain")), 0o644);
        assert_eq!(mode(&top.join("script")), 0o4755, "other bits stay");
        assert_eq!(mode(&tmp.path().join("outside")), 0o600, "links are not followed");

        assert!(change_mode(&top, ModeChange { mask: 0o500, bits: 0 }, true).1.is_none());
        assert_eq!(mode(&top), 0o255);
        assert!(change_mode(&top, ModeChange { mask: 0o700, bits: 0o700 }, true).1.is_none());
        assert_eq!((mode(&top), mode(&top.join("sub"))), (0o755, 0o755));
        assert_eq!(mode(&top.join("sub/plain")), 0o644);
    }

    #[test]
    fn owners_have_names() {
        let a = read_attributes(Path::new("/")).unwrap();
        assert_eq!((a.owner.as_str(), a.group.as_str()), ("root", "root"));
        assert_eq!(user_name(3_999_999_999), "3999999999");
        assert!(read_attributes(Path::new("/does/not/exist")).is_err());
    }
}

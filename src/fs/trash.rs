// src/fs/trash.rs — Freedesktop.org Trash specification 1.0, including per-volume trash folders
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use percent_encoding::{percent_decode, percent_encode, AsciiSet, NON_ALPHANUMERIC};

use crate::error::{Result, ThunderError};
use crate::fs::util::{self, exists, move_noreplace, remove_tree};

/// Same characters GLib leaves alone in a `Path=` value.
const PATH_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

const INFO_SUFFIX: &str = ".trashinfo";

#[derive(Debug, Clone)]
pub struct TrashItem {
    pub trash_name: String,
    pub trash_path: PathBuf,
    pub original_path: PathBuf,
    pub deletion_date: String,
}

pub fn default_trash_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp/.local/share"))
        .join("Trash")
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ThunderError::Op(e.to_string()))?
}

/// Moves `src` into `trash_root` and records where it came from.
pub async fn move_to_trash(src: &Path, trash_root: &Path) -> Result<TrashItem> {
    let (s, r) = (src.to_path_buf(), trash_root.to_path_buf());
    blocking(move || move_to_trash_sync(&s, &r)).await
}

pub async fn list_trash(trash_root: &Path) -> Result<Vec<TrashItem>> {
    let r = trash_root.to_path_buf();
    blocking(move || list_trash_sync(&r)).await
}

/// Restores a trashed item to the path recorded in its `.trashinfo`. Never replaces a file that
/// has taken the name in the meantime.
pub async fn restore_from_trash(trash_root: &Path, trash_name: &str) -> Result<PathBuf> {
    let (r, n) = (trash_root.to_path_buf(), OsString::from(trash_name));
    blocking(move || restore_sync(&r, &n)).await
}

/// Permanently deletes everything in `trash_root` and returns how many items were removed.
pub async fn empty_trash(trash_root: &Path) -> Result<usize> {
    let r = trash_root.to_path_buf();
    blocking(move || empty_trash_sync(&r, &mut |_| true)).await
}

// ---------------------------------------------------------------------------
// Choosing a trash folder
// ---------------------------------------------------------------------------

fn device_of(p: &Path) -> Option<u64> {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if let Ok(m) = std::fs::symlink_metadata(c) {
            return Some(m.dev());
        }
        cur = c.parent();
    }
    None
}

/// Topmost directory on the filesystem that holds `p`.
fn volume_top(p: &Path) -> Option<PathBuf> {
    let start = std::fs::canonicalize(p.parent()?).ok()?;
    let dev = std::fs::metadata(&start).ok()?.dev();
    let mut top = start.as_path();
    while let Some(up) = top.parent() {
        if std::fs::metadata(up).ok()?.dev() != dev {
            break;
        }
        top = up;
    }
    Some(top.to_path_buf())
}

fn make_private(p: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().mode(0o700).recursive(true).create(p)
}

/// Trash folder that can take `target` without copying it to another disk, or the home trash.
pub fn trash_root_for(target: &Path, home_trash: &Path) -> PathBuf {
    let home = home_trash.to_path_buf();
    let Ok(meta) = std::fs::symlink_metadata(target) else {
        return home;
    };
    if device_of(home_trash) == Some(meta.dev()) {
        return home;
    }
    let Some(top) = volume_top(target) else {
        return home;
    };
    let uid = unsafe { libc::getuid() };
    let shared = top.join(".Trash");
    if let Ok(m) = std::fs::symlink_metadata(&shared) {
        // The spec only allows a real directory with the sticky bit set.
        if m.is_dir() && m.mode() & 0o1000 != 0 {
            let mine = shared.join(uid.to_string());
            if make_private(&mine).is_ok() && owned_dir(&mine, uid) {
                return mine;
            }
        }
    }
    let mine = top.join(format!(".Trash-{uid}"));
    if make_private(&mine).is_ok() && owned_dir(&mine, uid) {
        return mine;
    }
    home
}

fn owned_dir(p: &Path, uid: u32) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.is_dir() && m.uid() == uid)
        .unwrap_or(false)
}

/// Existing trash folders: the home trash plus the ones at the top of each mounted volume.
pub fn all_trash_roots(home_trash: &Path, mount_points: &[PathBuf]) -> Vec<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let mut roots = vec![home_trash.to_path_buf()];
    for m in mount_points {
        for r in [m.join(".Trash").join(uid.to_string()), m.join(format!(".Trash-{uid}"))] {
            if owned_dir(&r, uid) && !roots.contains(&r) {
                roots.push(r);
            }
        }
    }
    roots
}

/// If `path` is an item directly inside a trash's `files` folder, returns `(trash_root, name)`.
pub fn split_trash_path(path: &Path) -> Option<(PathBuf, OsString)> {
    let files = path.parent()?;
    if files.file_name()? != "files" {
        return None;
    }
    let root = files.parent()?;
    if !is_trash_root(root) {
        return None;
    }
    Some((root.to_path_buf(), path.file_name()?.to_os_string()))
}

fn is_trash_root(root: &Path) -> bool {
    let named = root.file_name().map(|n| n.as_bytes().to_vec()).unwrap_or_default();
    let in_shared = root.parent().and_then(|p| p.file_name()) == Some(OsStr::new(".Trash"));
    root.join("info").is_dir() && (named == b"Trash" || named.starts_with(b".Trash-") || in_shared)
}

/// Directory that relative `Path=` values are based on; `None` for the home trash.
fn top_dir(root: &Path) -> Option<PathBuf> {
    let name = root.file_name()?.as_bytes();
    if name.starts_with(b".Trash-") {
        return Some(root.parent()?.to_path_buf());
    }
    let shared = root.parent()?;
    (shared.file_name()? == ".Trash").then(|| shared.parent().map(Path::to_path_buf))?
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

pub fn move_to_trash_sync(src: &Path, trash_root: &Path) -> Result<TrashItem> {
    let abs = std::path::absolute(src).map_err(|e| ThunderError::from_io(src, e))?;
    // Fail before creating bookkeeping files for something that is not there.
    std::fs::symlink_metadata(&abs).map_err(|e| ThunderError::from_io(&abs, e))?;
    let Some(name) = abs.file_name() else {
        return Err(ThunderError::Op("The root folder cannot be moved to the trash".into()));
    };
    if util::is_same_or_inside(trash_root, &abs) {
        return Err(ThunderError::Op(format!(
            "{} contains the trash itself and cannot be moved there",
            abs.display()
        )));
    }
    if let Some((root, _)) = split_trash_path(&abs) {
        return Err(ThunderError::Op(format!(
            "{} is already in the trash ({})",
            name.to_string_lossy(),
            root.display()
        )));
    }

    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    for d in [&files_dir, &info_dir] {
        make_private(d).map_err(|e| ThunderError::from_io(d, e))?;
    }

    let recorded = match top_dir(trash_root) {
        Some(top) => {
            let real = util::resolve_parent(&abs);
            real.strip_prefix(&top).map(Path::to_path_buf).unwrap_or(real)
        }
        None => abs.clone(),
    };
    let deletion_date = format_iso_local_now();
    let info = format!(
        "[Trash Info]\nPath={}\nDeletionDate={deletion_date}\n",
        percent_encode(recorded.as_os_str().as_bytes(), PATH_ENCODE_SET)
    );

    let base = shorten(&name.to_string_lossy(), 255 - INFO_SUFFIX.len() - 8);
    let (stem, ext) = util::split_name(OsStr::new(&base), false);
    let (stem, ext) = (stem.to_string_lossy(), ext.to_string_lossy());
    for n in 0u32.. {
        let trash_name = match (n, ext.is_empty()) {
            (0, _) => base.clone(),
            (_, true) => format!("{base}.{n}"),
            (_, false) => format!("{stem}.{n}.{ext}"),
        };
        let info_file = info_dir.join(format!("{trash_name}{INFO_SUFFIX}"));
        // Creating the info file exclusively is what reserves the name (spec, "Trash directories").
        let mut f = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&info_file)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ThunderError::from_io(&info_file, e)),
        };
        let undo_info = || {
            let _ = std::fs::remove_file(&info_file);
        };
        if let Err(e) = f.write_all(info.as_bytes()) {
            undo_info();
            return Err(ThunderError::from_io(&info_file, e));
        }
        let trash_path = files_dir.join(&trash_name);
        match move_noreplace(&abs, &trash_path) {
            Ok(()) => {
                return Ok(TrashItem { trash_name, trash_path, original_path: abs, deletion_date })
            }
            Err(ThunderError::AlreadyExists(_)) => undo_info(),
            Err(e) => {
                // After a cross-disk copy the source may be only partly deletable. The trashed copy
                // is complete then, so keep it restorable instead of orphaning it.
                if !exists(&trash_path) {
                    undo_info();
                }
                return Err(e);
            }
        }
    }
    unreachable!("ran out of trash names")
}

fn shorten(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn parse_info(raw: &[u8], root: &Path) -> Option<(PathBuf, String)> {
    let mut path = None;
    let mut date = String::new();
    for line in raw.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let (Some(v), None) = (line.strip_prefix(b"Path="), &path) {
            let bytes: Vec<u8> = percent_decode(v).collect();
            path = Some(PathBuf::from(OsString::from_vec(bytes)));
        } else if let Some(v) = line.strip_prefix(b"DeletionDate=") {
            date = String::from_utf8_lossy(v).into_owned();
        }
    }
    let path = path?;
    let full = if path.is_absolute() {
        path
    } else {
        top_dir(root)?.join(path)
    };
    // A crafted volume must not be able to restore outside of itself with `..`.
    if full.components().any(|c| c == std::path::Component::ParentDir) {
        return None;
    }
    Some((full, date))
}

fn info_path(root: &Path, name: &OsStr) -> PathBuf {
    let mut f = name.to_os_string();
    f.push(INFO_SUFFIX);
    root.join("info").join(f)
}

/// Original location and deletion date of one trashed item.
pub fn trash_info(root: &Path, name: &OsStr) -> Option<(PathBuf, String)> {
    parse_info(&std::fs::read(info_path(root, name)).ok()?, root)
}

pub fn list_trash_sync(trash_root: &Path) -> Result<Vec<TrashItem>> {
    let info_dir = trash_root.join("info");
    let names = match util::list_names(&info_dir) {
        Err(ThunderError::NotFound(_)) => return Ok(Vec::new()),
        r => r?,
    };
    let mut items = Vec::new();
    for fname in names {
        let Some(raw_name) = fname.as_bytes().strip_suffix(INFO_SUFFIX.as_bytes()) else {
            continue;
        };
        let name = OsStr::from_bytes(raw_name);
        let trash_path = trash_root.join("files").join(name);
        if !exists(&trash_path) {
            continue;
        }
        if let Some((original_path, deletion_date)) = trash_info(trash_root, name) {
            items.push(TrashItem {
                trash_name: name.to_string_lossy().into_owned(),
                trash_path,
                original_path,
                deletion_date,
            });
        }
    }
    Ok(items)
}

pub fn restore_sync(trash_root: &Path, trash_name: &OsStr) -> Result<PathBuf> {
    let info_file = info_path(trash_root, trash_name);
    let raw = std::fs::read(&info_file).map_err(|e| ThunderError::from_io(&info_file, e))?;
    let (original, _) = parse_info(&raw, trash_root).ok_or_else(|| {
        ThunderError::Op(format!(
            "The original location of {} is not known",
            trash_name.to_string_lossy()
        ))
    })?;
    if exists(&original) {
        return Err(ThunderError::AlreadyExists(original));
    }
    if let Some(parent) = original.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ThunderError::from_io(parent, e))?;
    }
    move_noreplace(&trash_root.join("files").join(trash_name), &original)?;
    let _ = std::fs::remove_file(&info_file);
    Ok(original)
}

/// Permanently deletes one item from the trash together with its info file.
pub fn purge_sync(root: &Path, name: &OsStr, step: &mut dyn FnMut(&Path) -> bool) -> Result<()> {
    remove_tree(&root.join("files").join(name), step)?;
    let _ = std::fs::remove_file(info_path(root, name));
    Ok(())
}

pub fn empty_trash_sync(root: &Path, step: &mut dyn FnMut(&Path) -> bool) -> Result<usize> {
    let mut removed = 0usize;
    let mut first_err = None;
    let names = match util::list_names(&root.join("files")) {
        Err(ThunderError::NotFound(_)) => Vec::new(),
        r => r?,
    };
    for n in names {
        match purge_sync(root, &n, step) {
            Ok(()) => removed += 1,
            Err(ThunderError::Cancelled) => return Err(ThunderError::Cancelled),
            Err(e) => first_err = first_err.or(Some(e)),
        }
    }
    // Leftover info files whose data is gone. Ones whose data could not be deleted stay useful.
    for fname in util::list_names(&root.join("info")).unwrap_or_default() {
        let data = fname.as_bytes().strip_suffix(INFO_SUFFIX.as_bytes()).map(OsStr::from_bytes);
        if data.is_none_or(|n| !exists(&root.join("files").join(n))) {
            let _ = std::fs::remove_file(root.join("info").join(&fname));
        }
    }
    let _ = std::fs::remove_file(root.join("directorysizes"));
    match first_err {
        Some(e) => Err(e),
        None => Ok(removed),
    }
}

fn format_iso_local_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return "1970-01-01T00:00:00".into();
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

// src/fs/trash.rs — Freedesktop.org Trash specification implementation
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};

use crate::error::{Result, ThunderError};

/// Path characters left unencoded per RFC 3986 path-abempty rules.
const PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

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

/// Moves `src` into `trash_root` (`$XDG_DATA_HOME/Trash` by default), creating
/// a compliant `info/<name>.trashinfo` file and handling `EXDEV` cross-device fallback.
pub async fn move_to_trash(src: &Path, trash_root: &Path) -> Result<TrashItem> {
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    tokio::fs::create_dir_all(&files_dir)
        .await
        .map_err(|e| ThunderError::from_io(&files_dir, e))?;
    tokio::fs::create_dir_all(&info_dir)
        .await
        .map_err(|e| ThunderError::from_io(&info_dir, e))?;

    let abs_src = if src.is_absolute() {
        src.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(src)
    };

    let base_name = abs_src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());

    let (trash_name, dest_file, info_file) =
        allocate_trash_name(&files_dir, &info_dir, &base_name).await?;

    let deletion_date = format_iso_local_now();
    let encoded_path =
        utf8_percent_encode(&abs_src.to_string_lossy(), PATH_ENCODE_SET).to_string();
    let info_content = format!(
        "[Trash Info]\nPath={encoded_path}\nDeletionDate={deletion_date}\n"
    );

    tokio::fs::write(&info_file, info_content.as_bytes())
        .await
        .map_err(|e| ThunderError::from_io(&info_file, e))?;

    if let Err(err) = tokio::fs::rename(&abs_src, &dest_file).await {
        if err.raw_os_error() == Some(libc::EXDEV) {
            let s = abs_src.clone();
            let d = dest_file.clone();
            let copy_res = tokio::task::spawn_blocking(move || copy_recursive_sync(&s, &d))
                .await
                .map_err(|e| ThunderError::Config(e.to_string()))?;
            if let Err(e) = copy_res {
                let _ = tokio::fs::remove_file(&info_file).await;
                return Err(e);
            }
            let _ = if abs_src.is_dir() {
                tokio::fs::remove_dir_all(&abs_src).await
            } else {
                tokio::fs::remove_file(&abs_src).await
            };
        } else {
            let _ = tokio::fs::remove_file(&info_file).await;
            return Err(ThunderError::from_io(&abs_src, err));
        }
    }

    Ok(TrashItem {
        trash_name,
        trash_path: dest_file,
        original_path: abs_src,
        deletion_date,
    })
}

async fn allocate_trash_name(
    files_dir: &Path,
    info_dir: &Path,
    base_name: &str,
) -> Result<(String, PathBuf, PathBuf)> {
    let mut candidate = base_name.to_string();
    for counter in 0..10_000u32 {
        if counter > 0 {
            let path = Path::new(base_name);
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(base_name);
            candidate = match path.extension().and_then(|e| e.to_str()) {
                Some(ext) if !stem.is_empty() && !base_name.starts_with('.') => {
                    format!("{stem}.{counter}.{ext}")
                }
                _ => format!("{base_name}.{counter}"),
            };
        }
        let dest = files_dir.join(&candidate);
        let info = info_dir.join(format!("{candidate}.trashinfo"));
        let dest_exists = tokio::fs::symlink_metadata(&dest).await.is_ok();
        let info_exists = tokio::fs::symlink_metadata(&info).await.is_ok();
        if !dest_exists && !info_exists {
            return Ok((candidate, dest, info));
        }
    }
    Err(ThunderError::Config(
        "Unable to allocate unique trash filename".into(),
    ))
}

/// Lists items stored in the Freedesktop Trash directory.
pub async fn list_trash(trash_root: &Path) -> Result<Vec<TrashItem>> {
    let info_dir = trash_root.join("info");
    let files_dir = trash_root.join("files");
    let mut rd = match tokio::fs::read_dir(&info_dir).await {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ThunderError::from_io(&info_dir, e)),
    };

    let mut items = Vec::new();
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| ThunderError::from_io(&info_dir, e))?
    {
        let fname = entry.file_name().to_string_lossy().into_owned();
        let Some(trash_name) = fname.strip_suffix(".trashinfo") else {
            continue;
        };
        let Ok(raw) = tokio::fs::read_to_string(entry.path()).await else {
            continue;
        };
        let mut original = None;
        let mut deletion_date = String::new();
        for line in raw.lines() {
            if let Some(v) = line.strip_prefix("Path=") {
                let decoded = percent_decode_str(v).decode_utf8_lossy().into_owned();
                original = Some(PathBuf::from(decoded));
            } else if let Some(v) = line.strip_prefix("DeletionDate=") {
                deletion_date = v.to_string();
            }
        }
        if let Some(original_path) = original {
            items.push(TrashItem {
                trash_name: trash_name.to_string(),
                trash_path: files_dir.join(trash_name),
                original_path,
                deletion_date,
            });
        }
    }
    Ok(items)
}

/// Restores a trashed item back to its original path recorded in `.trashinfo`.
pub async fn restore_from_trash(trash_root: &Path, trash_name: &str) -> Result<PathBuf> {
    let info_file = trash_root.join("info").join(format!("{trash_name}.trashinfo"));
    let trash_file = trash_root.join("files").join(trash_name);
    let raw = tokio::fs::read_to_string(&info_file)
        .await
        .map_err(|e| ThunderError::from_io(&info_file, e))?;

    let orig_str = raw
        .lines()
        .find_map(|l| l.strip_prefix("Path="))
        .ok_or_else(|| ThunderError::Config("Missing Path= in .trashinfo".into()))?;
    let original_path = PathBuf::from(percent_decode_str(orig_str).decode_utf8_lossy().into_owned());

    if let Some(parent) = original_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| ThunderError::from_io(parent, e))?;
    }

    if let Err(err) = tokio::fs::rename(&trash_file, &original_path).await {
        if err.raw_os_error() == Some(libc::EXDEV) {
            let s = trash_file.clone();
            let d = original_path.clone();
            tokio::task::spawn_blocking(move || copy_recursive_sync(&s, &d))
                .await
                .map_err(|e| ThunderError::Config(e.to_string()))??;
            let _ = if trash_file.is_dir() {
                tokio::fs::remove_dir_all(&trash_file).await
            } else {
                tokio::fs::remove_file(&trash_file).await
            };
        } else {
            return Err(ThunderError::from_io(&trash_file, err));
        }
    }

    let _ = tokio::fs::remove_file(&info_file).await;
    Ok(original_path)
}

/// Empties all files and `.trashinfo` records inside `trash_root`.
pub async fn empty_trash(trash_root: &Path) -> Result<usize> {
    let mut removed = 0usize;
    for sub in ["files", "info"] {
        let dir = trash_root.join(sub);
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let p = entry.path();
            let res = if entry
                .file_type()
                .await
                .map(|ft| ft.is_dir() && !ft.is_symlink())
                .unwrap_or(false)
            {
                tokio::fs::remove_dir_all(&p).await
            } else {
                tokio::fs::remove_file(&p).await
            };
            if res.is_ok() && sub == "files" {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

fn format_iso_local_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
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

fn copy_recursive_sync(src: &Path, dst: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(src).map_err(|e| ThunderError::from_io(src, e))?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src).map_err(|e| ThunderError::from_io(src, e))?;
        std::os::unix::fs::symlink(target, dst).map_err(|e| ThunderError::from_io(dst, e))?;
    } else if meta.is_dir() {
        std::fs::create_dir_all(dst).map_err(|e| ThunderError::from_io(dst, e))?;
        for entry in std::fs::read_dir(src).map_err(|e| ThunderError::from_io(src, e))? {
            let entry = entry.map_err(|e| ThunderError::from_io(src, e))?;
            copy_recursive_sync(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        std::fs::copy(src, dst).map_err(|e| ThunderError::from_io(dst, e))?;
    }
    Ok(())
}

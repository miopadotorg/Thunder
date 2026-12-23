// src/fs/mod.rs — Core filesystem domain types and zero-allocation formatters
pub mod archive;
pub mod desktop;
pub mod history;
pub mod mime;
pub mod mounts;
pub mod ops;
pub mod renamer;
pub mod scanner;
pub mod search;
pub mod thumbnail;
pub mod trash;
pub mod watcher;

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Directory,
    Regular,
    Symlink,
    BrokenSymlink,
    ArchiveEntry,
    Other,
}

impl FileKind {
    pub fn is_dir(self) -> bool {
        matches!(self, FileKind::Directory)
    }

    pub fn sort_rank(self) -> u8 {
        match self {
            FileKind::Directory => 0,
            FileKind::Symlink => 1,
            FileKind::Regular => 2,
            FileKind::ArchiveEntry => 3,
            FileKind::BrokenSymlink => 4,
            FileKind::Other => 5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FileKind::Directory => "Folder",
            FileKind::Regular => "File",
            FileKind::Symlink => "Symlink",
            FileKind::BrokenSymlink => "Broken Link",
            FileKind::ArchiveEntry => "Archive Item",
            FileKind::Other => "Special",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub path: PathBuf,
    pub kind: FileKind,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_ts: i64,
    pub mode: u32,
    pub mime: String,
    pub icon_name: String,
    pub symlink_target: Option<String>,
    pub is_hidden: bool,
    pub is_executable: bool,
}

impl FileEntry {
    pub fn is_image(&self) -> bool {
        !self.is_dir && self.mime.starts_with("image/")
    }

    pub fn is_video(&self) -> bool {
        !self.is_dir && self.mime.starts_with("video/")
    }

    pub fn is_pdf(&self) -> bool {
        !self.is_dir && self.mime == "application/pdf"
    }

    pub fn supports_thumbnail(&self) -> bool {
        self.is_image() || self.is_video() || self.is_pdf()
    }

    pub fn is_archive(&self) -> bool {
        if self.is_dir {
            return false;
        }
        let lower = self.name.to_ascii_lowercase();
        lower.ends_with(".zip")
            || lower.ends_with(".tar")
            || lower.ends_with(".tar.gz")
            || lower.ends_with(".tgz")
    }

    pub fn display_type(&self) -> &str {
        if self.kind == FileKind::BrokenSymlink {
            return "Broken Link";
        }
        if self.is_dir {
            return "Folder";
        }
        &self.mime
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskUsage {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Size,
    Modified,
    Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Ascending,
    Descending,
}

impl SortOrder {
    pub fn toggle(self) -> Self {
        match self {
            SortOrder::Ascending => SortOrder::Descending,
            SortOrder::Descending => SortOrder::Ascending,
        }
    }
}

/// Formats byte counts in compact binary IEC units (`1.4 MiB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if val >= 100.0 {
        format!("{val:.0} {}", UNITS[idx])
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

/// Thread-safe POSIX localtime formatter using `libc::localtime_r`.
pub fn format_timestamp(epoch_secs: i64) -> String {
    if epoch_secs <= 0 {
        return "—".into();
    }
    let t = epoch_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
    if ptr.is_null() {
        return epoch_secs.to_string();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Formats POSIX mode bits into compact `rwxr-xr-x` string.
pub fn format_mode(mode: u32) -> String {
    let mut out = String::with_capacity(9);
    let perms = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    for (bit, ch) in perms {
        out.push(if mode & bit != 0 { ch } else { '-' });
    }
    out
}

/// Compares two entries for deterministic natural-ish sorting.
pub fn compare_entries(
    a: &FileEntry,
    b: &FileEntry,
    col: SortColumn,
    order: SortOrder,
    folders_first: bool,
) -> std::cmp::Ordering {
    if folders_first && a.is_dir != b.is_dir {
        return if a.is_dir {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        };
    }

    let ord = match col {
        SortColumn::Name => natural_cmp(&a.name, &b.name),
        SortColumn::Size => a
            .size_bytes
            .cmp(&b.size_bytes)
            .then_with(|| natural_cmp(&a.name, &b.name)),
        SortColumn::Modified => a
            .modified_ts
            .cmp(&b.modified_ts)
            .then_with(|| natural_cmp(&a.name, &b.name)),
        SortColumn::Kind => a
            .mime
            .cmp(&b.mime)
            .then_with(|| a.kind.sort_rank().cmp(&b.kind.sort_rank()))
            .then_with(|| natural_cmp(&a.name, &b.name)),
    };

    match order {
        SortOrder::Ascending => ord,
        SortOrder::Descending => ord.reverse(),
    }
}

/// Case-insensitive comparison with numeric chunk ordering (`file2 < file10`).
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ia = a.bytes().peekable();
    let mut ib = b.bytes().peekable();

    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na: u64 = 0;
                let mut nb: u64 = 0;
                let mut da = 0usize;
                let mut db = 0usize;
                while let Some(d) = ia.peek().copied().filter(|d| d.is_ascii_digit()) {
                    na = na.saturating_mul(10).saturating_add((d - b'0') as u64);
                    da += 1;
                    ia.next();
                }
                while let Some(d) = ib.peek().copied().filter(|d| d.is_ascii_digit()) {
                    nb = nb.saturating_mul(10).saturating_add((d - b'0') as u64);
                    db += 1;
                    ib.next();
                }
                let cmp = na.cmp(&nb).then_with(|| da.cmp(&db));
                if cmp != std::cmp::Ordering::Equal {
                    return cmp;
                }
            }
            (Some(ca), Some(cb)) => {
                let cmp = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                if cmp != std::cmp::Ordering::Equal {
                    return cmp;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

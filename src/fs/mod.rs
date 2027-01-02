// src/fs/mod.rs — Core filesystem domain types, sorting and formatting
pub mod archive;
pub mod attrs;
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
pub mod util;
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

#[derive(Debug, Clone, PartialEq, Eq)]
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
        self.kind != FileKind::ArchiveEntry
            && !self.is_dir
            && (self.is_image() || self.is_video() || self.is_pdf() || thumbnail::has_thumbnailer(&self.mime))
    }

    pub fn is_archive(&self) -> bool {
        !self.is_dir && archive::detect_archive_format(std::path::Path::new(&self.name)).is_some()
    }

    pub fn display_type(&self) -> std::sync::Arc<str> {
        match (self.kind, self.is_dir) {
            (FileKind::BrokenSymlink, _) => "Broken link".into(),
            (FileKind::Symlink, true) => "Link to folder".into(),
            (_, true) => "Folder".into(),
            _ => mime::type_description(&self.mime),
        }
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

/// Stands for a modification time that could not be determined.
pub const UNKNOWN_TIME: i64 = i64::MIN;

/// Formats byte counts in compact binary IEC units (`1.4 MiB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0usize;
    // Values that would be rounded up to 1024 already belong to the next unit.
    while val >= 1023.5 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if val >= 99.95 {
        format!("{val:.0} {}", UNITS[idx])
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

/// Splits a timestamp into local date and time.
pub fn local_tm(epoch_secs: i64) -> Option<libc::tm> {
    if epoch_secs == UNKNOWN_TIME {
        return None;
    }
    let t = epoch_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
    (!ptr.is_null()).then_some(tm)
}

pub fn format_timestamp(epoch_secs: i64) -> String {
    match local_tm(epoch_secs) {
        Some(tm) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year as i64 + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        ),
        None => "—".into(),
    }
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// A time as people say it: "Today 14:05", "Yesterday 09:30", "3 Mar 18:12", and "3 Mar 2019"
/// for what is older than half a year.
pub fn format_recent(epoch_secs: i64, now: i64) -> String {
    let (Some(tm), Some(today), Some(yesterday)) = (local_tm(epoch_secs), local_tm(now), local_tm(now - 86_400)) else {
        return "—".into();
    };
    let same_day = |o: &libc::tm| (o.tm_year, o.tm_yday) == (tm.tm_year, tm.tm_yday);
    let time = format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
    // A space as wide as a digit keeps the days of one and two digits below each other.
    let day = format!("{:\u{2007}>2} {}", tm.tm_mday, MONTHS[tm.tm_mon.clamp(0, 11) as usize]);
    if same_day(&today) {
        format!("Today {time}")
    } else if same_day(&yesterday) {
        format!("Yesterday {time}")
    } else if (0..183 * 86_400).contains(&(now - epoch_secs)) {
        format!("{day} {time}")
    } else {
        format!("{day} {}", tm.tm_year as i64 + 1900)
    }
}

/// Formats permission bits like `ls`: `rwxr-xr-x`, with `s` and `t` for the special bits.
pub fn format_mode(mode: u32) -> String {
    let mut out = String::with_capacity(9);
    for (shift, special, set) in [(6, 0o4000, 's'), (3, 0o2000, 's'), (0, 0o1000, 't')] {
        let bits = mode >> shift;
        out.push(if bits & 4 != 0 { 'r' } else { '-' });
        out.push(if bits & 2 != 0 { 'w' } else { '-' });
        out.push(match (mode & special != 0, bits & 1 != 0) {
            (true, true) => set,
            (true, false) => set.to_ascii_uppercase(),
            (false, true) => 'x',
            (false, false) => '-',
        });
    }
    out
}

/// The size of a folder's own record says nothing about its content.
fn shown_size(e: &FileEntry) -> u64 {
    if e.is_dir { 0 } else { e.size_bytes }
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
        SortColumn::Size => shown_size(a)
            .cmp(&shown_size(b))
            .then_with(|| natural_cmp(&a.name, &b.name)),
        SortColumn::Modified => a
            .modified_ts
            .cmp(&b.modified_ts)
            .then_with(|| natural_cmp(&a.name, &b.name)),
        // Compares what the column shows; descriptions are only looked up when the types differ.
        SortColumn::Kind => (a.mime != b.mime || a.kind != b.kind)
            .then(|| natural_cmp(&a.display_type(), &b.display_type()))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| natural_cmp(&a.name, &b.name)),
    };

    match order {
        SortOrder::Ascending => ord,
        SortOrder::Descending => ord.reverse(),
    }
}

/// Case-insensitive comparison with numeric chunk ordering (`file2 < file10`). Names that differ
/// only in case or leading zeros still get a fixed order.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let (mut ra, mut rb) = (a, b);
    loop {
        let (da, db) = (digits(ra), digits(rb));
        if da > 0 && db > 0 {
            let na = ra[..da].trim_start_matches('0');
            let nb = rb[..db].trim_start_matches('0');
            // Without leading zeros the longer run of digits is the larger number.
            let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if ord != Ordering::Equal {
                return ord;
            }
            (ra, rb) = (&ra[da..], &rb[db..]);
            continue;
        }
        let (mut ca, mut cb) = (ra.chars(), rb.chars());
        match (ca.next(), cb.next()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                if x != y {
                    let ord = x.to_lowercase().cmp(y.to_lowercase());
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                (ra, rb) = (ca.as_str(), cb.as_str());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn times_are_told_as_people_do() {
        let mut tm = local_tm(1_790_000_000).unwrap();
        (tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (12, 0, 0, -1);
        let noon = unsafe { libc::mktime(&mut tm) };
        let hour = 3600;
        assert_eq!(format_recent(noon - 2 * hour, noon), "Today 10:00");
        assert_eq!(format_recent(noon - 13 * hour, noon), "Yesterday 23:00");
        let earlier = format_recent(noon - 72 * hour, noon);
        assert!(earlier.ends_with(":00") && earlier.contains(MONTHS[local_tm(noon - 72 * hour).unwrap().tm_mon as usize]), "{earlier}");
        assert!(format_recent(noon - 400 * 24 * hour, noon).ends_with("2025"));
        assert!(format_recent(noon + 3 * 24 * hour, noon).ends_with("2026"), "a time to come is given with its year");
        assert_eq!(format_recent(UNKNOWN_TIME, noon), "—");
    }

    #[test]
    fn natural_order_is_consistent() {
        let names = [
            "", "0", "00", "1", "01", "9", "10", "010", "a", "A", "a1", "A01", "a1b", "a01B", "a10", "a 2", "ä", "Ä", "İ", "i", "i\u{307}", "ß", "ss",
            "file2.txt", "file10.txt", "File2.txt", ".x", ":", "/", "~", "99999999999999999999999", "日本", "K", "k", "K",
        ];
        for a in names {
            for b in names {
                assert_eq!(natural_cmp(a, b), natural_cmp(b, a).reverse(), "{a:?} {b:?}");
                assert_eq!(natural_cmp(a, b) == Ordering::Equal, a == b, "{a:?} {b:?}");
                for c in names {
                    if natural_cmp(a, b).is_lt() && natural_cmp(b, c).is_lt() {
                        assert!(natural_cmp(a, c).is_lt(), "{a:?} < {b:?} < {c:?}");
                    }
                }
            }
        }
        assert!(natural_cmp("file2.txt", "file10.txt").is_lt());
        assert!(natural_cmp("File2.txt", "file10.txt").is_lt());
    }
}

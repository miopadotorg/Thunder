// src/fs/archive.rs — Browsing, extracting and creating archives (zip, 7z, tar with gzip, bzip2,
// xz or zstd, and single compressed files).
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::error::{Result, ThunderError};
use crate::fs::mime::{guess_mime_fast, icon_name_for};
use crate::fs::util::{exists, list_names, move_noreplace, set_mtime, temp_sibling, unique_path};
use crate::fs::{local_tm, FileEntry, FileKind, UNKNOWN_TIME};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveItem {
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size_bytes: u64,
    pub modified_ts: i64,
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    None,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    SevenZ,
    Tar(Codec),
    /// One compressed file that is not a tar archive, such as `notes.txt.gz`.
    Single(Codec),
}

const SUFFIXES: &[(&str, ArchiveFormat)] = &[
    (".tar.gz", ArchiveFormat::Tar(Codec::Gzip)),
    (".tgz", ArchiveFormat::Tar(Codec::Gzip)),
    (".tar.bz2", ArchiveFormat::Tar(Codec::Bzip2)),
    (".tbz2", ArchiveFormat::Tar(Codec::Bzip2)),
    (".tbz", ArchiveFormat::Tar(Codec::Bzip2)),
    (".tar.xz", ArchiveFormat::Tar(Codec::Xz)),
    (".txz", ArchiveFormat::Tar(Codec::Xz)),
    (".tar.zst", ArchiveFormat::Tar(Codec::Zstd)),
    (".tzst", ArchiveFormat::Tar(Codec::Zstd)),
    (".tar", ArchiveFormat::Tar(Codec::None)),
    (".zip", ArchiveFormat::Zip),
    (".jar", ArchiveFormat::Zip),
    (".apk", ArchiveFormat::Zip),
    (".whl", ArchiveFormat::Zip),
    (".xpi", ArchiveFormat::Zip),
    (".7z", ArchiveFormat::SevenZ),
    (".gz", ArchiveFormat::Single(Codec::Gzip)),
    (".bz2", ArchiveFormat::Single(Codec::Bzip2)),
    (".xz", ArchiveFormat::Single(Codec::Xz)),
    (".zst", ArchiveFormat::Single(Codec::Zstd)),
];

/// Extensions that `create_archive` can write.
pub const CREATABLE: &[&str] = &["zip", "tar.gz", "tar.xz", "tar.zst", "tar.bz2", "tar"];

fn split_suffix(path: &Path) -> Option<(String, ArchiveFormat)> {
    let name = path.file_name()?.to_string_lossy();
    let lower = name.to_ascii_lowercase();
    let (sfx, fmt) = SUFFIXES
        .iter()
        .find(|(s, _)| lower.ends_with(s) && lower.len() > s.len())?;
    Some((name[..name.len() - sfx.len()].to_string(), *fmt))
}

pub fn detect_archive_format(path: &Path) -> Option<ArchiveFormat> {
    split_suffix(path).map(|(_, f)| f)
}

/// File name without the archive extension.
pub fn archive_stem(path: &Path) -> String {
    match split_suffix(path) {
        Some((stem, _)) => stem,
        None => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
    }
}

/// Turns the name of an archive entry into a relative path. `..` is refused; leading slashes are
/// dropped, as `tar` does.
fn clean_path(raw: &Path) -> Result<PathBuf> {
    let blocked = || ThunderError::ArchiveTraversal(raw.display().to_string());
    if raw.as_os_str().as_bytes().contains(&0) {
        return Err(blocked());
    }
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return Err(blocked()),
        }
    }
    Ok(clean)
}

/// Zip and 7z archives made on Windows may use backslashes as separators.
fn foreign_path(name: &str) -> PathBuf {
    PathBuf::from(name.replace('\\', "/"))
}

fn bad(e: impl std::fmt::Display) -> ThunderError {
    ThunderError::Archive(e.to_string())
}

fn unsupported(path: &Path) -> ThunderError {
    bad(format!("unsupported format: {}", path.display()))
}

// --- progress ------------------------------------------------------------------------------------

/// Called with the name of an entry when it starts and with the number of archive bytes handled.
/// Returning false cancels.
pub type Hook<'a> = &'a mut dyn FnMut(Option<&str>, u64) -> bool;

struct Meter<'a> {
    hook: RefCell<Hook<'a>>,
    cancelled: Cell<bool>,
}

impl<'a> Meter<'a> {
    fn new(hook: Hook<'a>) -> Self {
        Self { hook: RefCell::new(hook), cancelled: Cell::new(false) }
    }

    fn step(&self, name: Option<&str>, bytes: u64) -> io::Result<()> {
        if self.cancelled.get() || !(self.hook.borrow_mut())(name, bytes) {
            self.cancelled.set(true);
            return Err(io::Error::other("cancelled"));
        }
        Ok(())
    }

    /// Reports a cancel as such, whatever error the decoder made of it.
    fn settle<T>(&self, res: Result<T>) -> Result<T> {
        if self.cancelled.get() {
            Err(ThunderError::Cancelled)
        } else {
            res
        }
    }
}

/// Reader that reports every read to the meter.
struct Metered<'m, 'a, R> {
    inner: R,
    meter: &'m Meter<'a>,
}

impl<R: Read> Read for Metered<'_, '_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.meter.step(None, n as u64)?;
        Ok(n)
    }
}

impl<R: Seek> Seek for Metered<'_, '_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

// --- reading -------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum MemberKind {
    File,
    Dir,
    Symlink(PathBuf),
    Hardlink(PathBuf),
}

struct Member {
    path: PathBuf,
    kind: MemberKind,
    size: u64,
    mtime: Option<i64>,
    mode: Option<u32>,
}

type Visitor<'v> = &'v mut dyn FnMut(Member, &mut dyn Read) -> Result<()>;

/// Calls `f` for every file, folder and link. With `listing` set the data reader may be empty.
fn visit(path: &Path, listing: bool, meter: &Meter, f: Visitor) -> Result<()> {
    let format = detect_archive_format(path).ok_or_else(|| unsupported(path))?;
    let file = File::open(path).map_err(|e| ThunderError::from_io(path, e))?;
    let modified = file.metadata().map(|m| m.mtime()).ok();
    let src = BufReader::with_capacity(128 * 1024, Metered { inner: file, meter });
    let res = match format {
        ArchiveFormat::Zip => visit_zip(src, listing, f),
        ArchiveFormat::SevenZ => visit_7z(src, listing, f),
        ArchiveFormat::Tar(c) => decoder(c, src).and_then(|r| visit_tar(r, f)),
        ArchiveFormat::Single(c) => decoder(c, src).and_then(|mut r| {
            let size = if listing { io::copy(&mut r, &mut io::sink()).map_err(bad)? } else { 0 };
            let member = Member {
                path: archive_stem(path).into(),
                kind: MemberKind::File,
                size,
                mtime: modified,
                mode: None,
            };
            f(member, &mut r)
        }),
    };
    meter.settle(res)
}

fn decoder<'r>(codec: Codec, src: impl io::BufRead + 'r) -> Result<Box<dyn Read + 'r>> {
    Ok(match codec {
        Codec::None => Box::new(src),
        Codec::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(src)),
        Codec::Bzip2 => Box::new(bzip2::bufread::MultiBzDecoder::new(src)),
        Codec::Xz => Box::new(lzma_rust2::XzReader::new(src, true)),
        Codec::Zstd => Box::new(zstd::Decoder::with_buffer(src).map_err(bad)?),
    })
}

fn visit_tar(reader: Box<dyn Read + '_>, f: Visitor) -> Result<()> {
    let mut ar = tar::Archive::new(reader);
    for entry in ar.entries().map_err(bad)? {
        let mut e = entry.map_err(bad)?;
        let path = PathBuf::from(OsStr::from_bytes(&e.path_bytes()));
        let link = e.link_name_bytes().map(|l| PathBuf::from(OsStr::from_bytes(&l)));
        let ty = e.header().entry_type();
        let kind = if ty.is_dir() {
            MemberKind::Dir
        } else if ty.is_symlink() {
            MemberKind::Symlink(link.ok_or_else(|| bad("symlink without a target"))?)
        } else if ty.is_hard_link() {
            MemberKind::Hardlink(link.ok_or_else(|| bad("hard link without a target"))?)
        } else if ty.is_file() || ty.is_contiguous() || ty.is_gnu_sparse() {
            // Very old archives mark folders only by a trailing slash.
            if path.as_os_str().as_bytes().ends_with(b"/") {
                MemberKind::Dir
            } else {
                MemberKind::File
            }
        } else {
            continue; // global headers, devices and pipes
        };
        let member = Member {
            path,
            kind,
            size: e.size(),
            mtime: e.header().mtime().ok().and_then(|t| i64::try_from(t).ok()),
            mode: e.header().mode().ok(),
        };
        f(member, &mut e)?;
    }
    Ok(())
}

fn visit_zip(src: impl Read + Seek, listing: bool, f: Visitor) -> Result<()> {
    let mut ar = zip::ZipArchive::new(src).map_err(bad)?;
    for i in 0..ar.len() {
        let meta = ar.by_index_data(i).map_err(bad)?;
        let name = meta.name().map_err(bad)?.into_owned();
        let mut member = Member {
            path: foreign_path(&name),
            kind: if meta.is_dir() { MemberKind::Dir } else { MemberKind::File },
            size: meta.size(),
            mtime: zip_mtime(&meta),
            mode: meta.unix_mode().filter(|m| m & 0o777 != 0),
        };
        let symlink = meta.is_symlink();
        if listing {
            if symlink {
                member.kind = MemberKind::Symlink(PathBuf::new());
            }
            f(member, &mut io::empty())?;
            continue;
        }
        if meta.encrypted() {
            return Err(bad(format!("“{name}” is password-protected, which is not supported")));
        }
        let mut data = ar.by_index(i).map_err(|e| bad(format!("“{name}”: {e}")))?;
        // More precise than the classic field and independent of the time zone.
        let exact = data.extra_data_fields().find_map(|x| match x {
            zip::ExtraField::ExtendedTimestamp(t) => t.mod_time(),
            _ => None,
        });
        if let Some(t) = exact {
            member.mtime = Some(t as i32 as i64);
        }
        if symlink {
            member.kind = MemberKind::Symlink(read_target(&mut data)?);
        }
        f(member, &mut data)?;
    }
    Ok(())
}

fn zip_mtime(e: &zip::read::ZipFileEntry) -> Option<i64> {
    // The classic field holds local time.
    let d = e.last_modified()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = d.year() as i32 - 1900;
    tm.tm_mon = d.month() as i32 - 1;
    tm.tm_mday = d.day() as i32;
    tm.tm_hour = d.hour() as i32;
    tm.tm_min = d.minute() as i32;
    tm.tm_sec = d.second() as i32;
    tm.tm_isdst = -1;
    Some(unsafe { libc::mktime(&mut tm) })
}

fn visit_7z(src: impl Read + Seek, listing: bool, f: Visitor) -> Result<()> {
    use sevenz_rust2::{Error, EntryDecision};
    let explain = |e: Error| match e {
        Error::PasswordRequired | Error::MaybeBadPassword(_) => {
            bad("it is password-protected, which is not supported")
        }
        e => bad(e),
    };
    let member = |e: &sevenz_rust2::ArchiveEntry| {
        let attr = e.windows_attributes;
        let unix = (e.has_windows_attributes && attr & 0x8000 != 0).then_some(attr >> 16);
        let m = Member {
            path: foreign_path(&e.name),
            kind: if e.is_directory { MemberKind::Dir } else { MemberKind::File },
            size: e.size,
            mtime: e.has_last_modified_date.then(|| {
                let t = std::time::SystemTime::from(e.last_modified_date);
                match t.duration_since(std::time::UNIX_EPOCH) {
                    Ok(d) => d.as_secs() as i64,
                    Err(before) => -(before.duration().as_secs() as i64),
                }
            }),
            mode: unix.filter(|m| m & 0o777 != 0),
        };
        (m, unix.is_some_and(|m| m & libc::S_IFMT == libc::S_IFLNK))
    };

    let mut ar = sevenz_rust2::ArchiveReader::new(src, sevenz_rust2::Password::empty()).map_err(explain)?;
    if listing {
        for e in ar.archive().files.iter().filter(|e| !e.is_anti_item) {
            let (mut m, symlink) = member(e);
            if symlink {
                m.kind = MemberKind::Symlink(PathBuf::new());
            }
            f(m, &mut io::empty())?;
        }
        return Ok(());
    }
    let mut failed = None;
    ar.for_each_entries_with_decision(|e, mut data| {
        if e.is_anti_item {
            return Ok(EntryDecision::Continue);
        }
        let (mut m, symlink) = member(e);
        let res = if symlink {
            read_target(&mut data).and_then(|t| {
                m.kind = MemberKind::Symlink(t);
                f(m, data)
            })
        } else {
            f(m, data)
        };
        Ok(match res {
            Ok(()) => EntryDecision::Continue,
            Err(e) => {
                failed = Some(e);
                EntryDecision::Stop
            }
        })
    })
    .map_err(explain)?;
    failed.map_or(Ok(()), Err)
}

/// Zip and 7z store the target of a symlink as its content.
fn read_target(data: &mut dyn Read) -> Result<PathBuf> {
    let mut b = Vec::new();
    data.take(libc::PATH_MAX as u64).read_to_end(&mut b).map_err(bad)?;
    Ok(PathBuf::from(OsStr::from_bytes(&b)))
}

// --- listing -------------------------------------------------------------------------------------

type CacheKey = (PathBuf, i64, i64, u64, u64);

/// The last archive listed, so moving between its folders does not decompress it again.
static LAST_LISTING: Mutex<Option<(CacheKey, Arc<Vec<ArchiveItem>>)>> = Mutex::new(None);

pub fn list_archive_all_sync(path: &Path) -> Result<Arc<Vec<ArchiveItem>>> {
    list_all(path, &mut |_, _| true)
}

fn list_all(path: &Path, hook: Hook) -> Result<Arc<Vec<ArchiveItem>>> {
    let m = std::fs::metadata(path).map_err(|e| ThunderError::from_io(path, e))?;
    let key = (path.to_path_buf(), m.mtime(), m.mtime_nsec(), m.len(), m.ino());
    if let Some((k, items)) = &*LAST_LISTING.lock() {
        if *k == key {
            return Ok(items.clone());
        }
    }
    let mut items = Vec::new();
    visit(path, true, &Meter::new(hook), &mut |m, _| {
        let Ok(rel) = clean_path(&m.path) else { return Ok(()) };
        if !rel.as_os_str().is_empty() {
            items.push(ArchiveItem {
                path: rel.to_string_lossy().into_owned(),
                is_dir: m.kind == MemberKind::Dir,
                is_symlink: matches!(m.kind, MemberKind::Symlink(_)),
                size_bytes: m.size,
                modified_ts: m.mtime.unwrap_or(UNKNOWN_TIME),
                mode: m.mode,
            });
        }
        Ok(())
    })?;
    let items = Arc::new(items);
    *LAST_LISTING.lock() = Some((key, items.clone()));
    Ok(items)
}

/// Lists the direct children of `inner_dir` as entries whose path is relative to the archive.
/// Stops early once `keep_going` returns false.
pub async fn list_archive_dir(
    archive_path: PathBuf,
    inner_dir: String,
    keep_going: impl Fn() -> bool + Send + 'static,
) -> Result<Vec<FileEntry>> {
    tokio::task::spawn_blocking(move || {
        let items = list_all(&archive_path, &mut |_, _| keep_going())?;
        Ok(children_of(&items, &inner_dir))
    })
    .await
    .map_err(bad)?
}

pub fn list_archive_dir_sync(archive_path: &Path, inner_dir: &str) -> Result<Vec<FileEntry>> {
    Ok(children_of(&*list_archive_all_sync(archive_path)?, inner_dir))
}

fn children_of(items: &[ArchiveItem], inner_dir: &str) -> Vec<FileEntry> {
    let base = inner_dir.trim_matches('/');
    let mut children: BTreeMap<&str, FileEntry> = BTreeMap::new();
    for item in items {
        let rel = if base.is_empty() {
            item.path.as_str()
        } else {
            match item.path.strip_prefix(base).and_then(|r| r.strip_prefix('/')) {
                Some(r) => r,
                None => continue,
            }
        };
        let (name, below) = match rel.split_once('/') {
            Some((first, _)) => (first, true),
            None => (rel, false),
        };
        if below && children.get(name).is_some_and(|c| c.is_dir) {
            continue;
        }
        let is_dir = below || item.is_dir;
        let kind = if is_dir {
            FileKind::Directory
        } else if item.is_symlink {
            FileKind::Symlink
        } else {
            FileKind::ArchiveEntry
        };
        let mime = guess_mime_fast(name, kind).to_string();
        let mode = item
            .mode
            .filter(|_| !below)
            .map_or(if is_dir { 0o755 } else { 0o644 }, |m| m & 0o7777);
        let is_executable = !is_dir && mode & 0o111 != 0;
        let entry = FileEntry {
            name: name.to_string(),
            path: if base.is_empty() { name.into() } else { format!("{base}/{name}").into() },
            kind,
            is_dir,
            size_bytes: if is_dir { 0 } else { item.size_bytes },
            modified_ts: if below { UNKNOWN_TIME } else { item.modified_ts },
            mode,
            icon_name: icon_name_for(&mime, kind, is_executable).to_string(),
            mime,
            symlink_target: None,
            is_hidden: name.starts_with('.'),
            is_executable,
        };
        // As when extracting, a repeated name replaces the earlier entry.
        children.insert(name, entry);
    }
    children.into_values().collect()
}

// --- extracting ----------------------------------------------------------------------------------

/// Entries are unpacked into a new private folder that is thrown away on failure. Nothing that
/// already exists can be overwritten, and symlinks are only created after all files have been
/// written, so an archive cannot write through a link of its own.
struct Stage {
    root: PathBuf,
    dest: PathBuf,
    links: BTreeMap<PathBuf, PathBuf>,
    dir_times: Vec<(PathBuf, i64)>,
    count: usize,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Stage {
    fn new(dest: &Path) -> Result<Self> {
        let root = temp_sibling(&dest.join("x"));
        std::fs::create_dir(&root).map_err(|e| ThunderError::from_io(dest, e))?;
        Ok(Self {
            root,
            dest: dest.to_path_buf(),
            links: BTreeMap::new(),
            dir_times: Vec::new(),
            count: 0,
        })
    }

    fn add(&mut self, rel: PathBuf, m: Member, data: &mut dyn Read) -> Result<()> {
        let target = self.root.join(&rel);
        // Errors name the place the user knows about, not the staging folder.
        let shown = self.dest.join(&rel);
        let fail = |e| ThunderError::from_io(&shown, e);
        self.count += 1;
        if m.kind == MemberKind::Dir {
            std::fs::create_dir_all(&target).map_err(fail)?;
            self.dir_times.extend(m.mtime.map(|t| (target, t)));
            return Ok(());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        self.links.remove(&rel);
        if exists(&target) {
            std::fs::remove_file(&target).map_err(fail)?;
        }
        match m.kind {
            MemberKind::Symlink(to) => {
                self.links.insert(rel, to);
            }
            MemberKind::Hardlink(to) => {
                let to = clean_path(&to)?;
                match self.links.get(&to).cloned() {
                    Some(t) => drop(self.links.insert(rel, t)),
                    None => std::fs::hard_link(self.root.join(to), &target).map_err(fail)?,
                }
            }
            _ => {
                let mut out = File::options()
                    .write(true)
                    .create_new(true)
                    .mode(m.mode.map_or(0o666, |m| m & 0o777))
                    .open(&target)
                    .map_err(fail)?;
                let mut buf = vec![0u8; 128 * 1024];
                loop {
                    let n = match data.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(bad(format!("“{}”: {e}", rel.display()))),
                    };
                    out.write_all(&buf[..n]).map_err(fail)?;
                }
                if let Some(t) = m.mtime {
                    set_mtime(&out, t);
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        for (rel, to) in std::mem::take(&mut self.links) {
            std::os::unix::fs::symlink(&to, self.root.join(&rel))
                .map_err(|e| ThunderError::from_io(self.dest.join(&rel), e))?;
        }
        for (dir, t) in self.dir_times.drain(..).rev() {
            if let Ok(f) = File::open(&dir) {
                set_mtime(&f, t);
            }
        }
        Ok(())
    }
}

/// Unpacks into a staging folder inside `dest_dir`; `members` limits it to those entries and
/// everything below them.
fn unpack(archive: &Path, members: Option<&[String]>, dest_dir: &Path, hook: Hook) -> Result<Stage> {
    let mut stage = Stage::new(dest_dir)?;
    let meter = Meter::new(hook);
    let wanted = |rel: &Path| {
        let Some(list) = members else { return true };
        let rel = rel.to_string_lossy();
        list.iter()
            .any(|m| rel.strip_prefix(m.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')))
    };
    let res = visit(archive, false, &meter, &mut |m, data| {
        let rel = clean_path(&m.path)?;
        let _ = meter.step(Some(&rel.to_string_lossy()), 0);
        if meter.cancelled.get() {
            return Err(ThunderError::Cancelled);
        }
        if rel.as_os_str().is_empty() || !wanted(&rel) {
            return Ok(());
        }
        stage.add(rel, m, data)
    });
    meter.settle(res)?;
    stage.finish()?;
    Ok(stage)
}

/// Size of the archive, against which the bytes given to the hook can be compared.
pub fn archive_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Extracts next to other files without touching them. An archive with a single top-level item
/// gives that item, any other archive gets a folder named after it. Returns the new path.
pub fn extract_to_new(archive: &Path, dest_dir: &Path, hook: Hook) -> Result<PathBuf> {
    let stage = unpack(archive, None, dest_dir, hook)?;
    let names = list_names(&stage.root)?;
    let (from, to) = match names.as_slice() {
        [] => return Err(bad(format!("“{}” is empty", archive.display()))),
        [one] => (stage.root.join(one), dest_dir.join(one)),
        _ => (stage.root.clone(), dest_dir.join(archive_stem(archive))),
    };
    let to = unique_path(&to, from.is_dir());
    move_noreplace(&from, &to)?;
    Ok(to)
}

/// Extracts single entries, given by their path inside the archive, directly into `dest_dir`.
pub fn extract_members(
    archive: &Path,
    members: &[String],
    dest_dir: &Path,
    hook: Hook,
) -> Result<Vec<PathBuf>> {
    let stage = unpack(archive, Some(members), dest_dir, hook)?;
    let mut out = Vec::new();
    for m in members {
        let from = stage.root.join(clean_path(Path::new(m))?);
        let Some(name) = from.file_name().filter(|_| exists(&from)) else {
            return Err(bad(format!("“{m}” was not found")));
        };
        let to = unique_path(&dest_dir.join(name), from.is_dir());
        move_noreplace(&from, &to)?;
        out.push(to);
    }
    Ok(out)
}

/// Extracts everything into `dest_dir`, merging with existing folders. Files whose name is taken
/// get a number. Returns the number of entries.
pub fn extract_archive_sync(archive_path: &Path, dest_dir: &Path) -> Result<usize> {
    std::fs::create_dir_all(dest_dir).map_err(|e| ThunderError::from_io(dest_dir, e))?;
    let stage = unpack(archive_path, None, dest_dir, &mut |_, _| true)?;
    settle_into(&stage.root, dest_dir)?;
    Ok(stage.count)
}

fn settle_into(from: &Path, to: &Path) -> Result<()> {
    let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    for name in list_names(from)? {
        let (src, dst) = (from.join(&name), to.join(&name));
        if real_dir(&src) && real_dir(&dst) {
            settle_into(&src, &dst)?;
        } else {
            move_noreplace(&src, &unique_path(&dst, src.is_dir()))?;
        }
    }
    Ok(())
}

// --- creating ------------------------------------------------------------------------------------

/// Writes `sources` to a new archive whose format follows from its name. The archive only appears
/// under that name once it is complete.
pub fn create_archive(sources: &[PathBuf], out: &Path, hook: Hook) -> Result<()> {
    if exists(out) {
        return Err(ThunderError::AlreadyExists(out.to_path_buf()));
    }
    let tmp = temp_sibling(out);
    let meter = Meter::new(hook);
    let res = File::create_new(&tmp)
        .map_err(|e| ThunderError::from_io(out, e))
        .and_then(|f| write_archive(sources, out, &tmp, f, &meter));
    let res = meter.settle(res).and_then(|_| move_noreplace(&tmp, out));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn write_archive(sources: &[PathBuf], out: &Path, tmp: &Path, file: File, meter: &Meter) -> Result<()> {
    let fail = |e: io::Error| ThunderError::from_io(out, e);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8)) as u32;
    let file = BufWriter::with_capacity(256 * 1024, file);
    let members = |sink: &mut dyn Sink| pack(sources, tmp, meter, sink);
    match detect_archive_format(out) {
        Some(ArchiveFormat::Zip) => {
            let mut z = zip::ZipWriter::new(file);
            members(&mut z)?;
            z.finish().map_err(bad)?.flush().map_err(fail)
        }
        Some(ArchiveFormat::Tar(codec)) => match codec {
            Codec::None => pack_tar(file, members)?.flush().map_err(fail),
            Codec::Gzip => {
                let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
                pack_tar(enc, members)?.finish().and_then(|mut w| w.flush()).map_err(fail)
            }
            Codec::Bzip2 => {
                let enc = bzip2::write::BzEncoder::new(file, bzip2::Compression::best());
                pack_tar(enc, members)?.finish().and_then(|mut w| w.flush()).map_err(fail)
            }
            Codec::Xz => {
                let mut opts = lzma_rust2::XzOptions::with_preset(6);
                opts.set_block_size(std::num::NonZeroU64::new(24 << 20));
                let enc = lzma_rust2::XzWriterMt::new(file, opts, threads).map_err(fail)?;
                pack_tar(enc, members)?.finish().and_then(|mut w| w.flush()).map_err(fail)
            }
            Codec::Zstd => {
                let mut enc = zstd::Encoder::new(file, 6).map_err(fail)?;
                enc.multithread(threads).map_err(fail)?;
                pack_tar(enc, members)?.finish().and_then(|mut w| w.flush()).map_err(fail)
            }
        },
        _ => Err(unsupported(out)),
    }
}

fn pack_tar<W: Write>(
    w: W,
    fill: impl FnOnce(&mut dyn Sink) -> Result<()>,
) -> Result<W> {
    let mut b = tar::Builder::new(w);
    fill(&mut b)?;
    b.into_inner().map_err(bad)
}

trait Sink {
    fn dir(&mut self, name: &Path, m: &Metadata) -> Result<()>;
    fn symlink(&mut self, name: &Path, to: &Path, m: &Metadata) -> Result<()>;
    fn file(&mut self, name: &Path, data: &mut dyn Read, m: &Metadata) -> Result<()>;
}

/// Feeds all sources to `sink`. Pipes, sockets and devices are left out.
fn pack(sources: &[PathBuf], own: &Path, meter: &Meter, sink: &mut dyn Sink) -> Result<()> {
    let own = std::fs::symlink_metadata(own).map(|m| (m.dev(), m.ino())).ok();
    let mut used = HashSet::new();
    for src in sources {
        let base = src
            .file_name()
            .ok_or_else(|| ThunderError::Op(format!("{} cannot be compressed", src.display())))?;
        // Items picked in different folders can share a name.
        let mut top = PathBuf::from(base);
        let mut n = 1;
        while !used.insert(top.clone()) {
            top = PathBuf::from(format!("{n}-{}", base.to_string_lossy()));
            n += 1;
        }
        for e in walkdir::WalkDir::new(src).follow_links(false).sort_by_file_name() {
            let e = e.map_err(|e| {
                let path = e.path().unwrap_or(src).to_path_buf();
                match e.into_io_error() {
                    Some(io) => ThunderError::from_io(path, io),
                    None => ThunderError::Op(format!("{} cannot be read", path.display())),
                }
            })?;
            let path = e.path();
            let fail = |e| ThunderError::from_io(path, e);
            let m = std::fs::symlink_metadata(path).map_err(fail)?;
            if own == Some((m.dev(), m.ino())) {
                continue;
            }
            let name = match path.strip_prefix(src) {
                Ok(rel) if !rel.as_os_str().is_empty() => top.join(rel),
                _ => top.clone(),
            };
            if m.is_dir() {
                meter.step(None, 0).map_err(fail)?;
                sink.dir(&name, &m)?;
                continue;
            }
            meter.step(Some(&name.to_string_lossy()), 0).map_err(fail)?;
            if m.is_symlink() {
                sink.symlink(&name, &std::fs::read_link(path).map_err(fail)?, &m)?;
            } else if m.is_file() {
                let f = File::open(path).map_err(fail)?;
                let mut data = Exact { inner: Metered { inner: f, meter }, left: m.len() };
                sink.file(&name, &mut data, &m).map_err(|e| match e {
                    ThunderError::Archive(msg) => bad(format!("{}: {msg}", path.display())),
                    e => e,
                })?;
            }
        }
    }
    Ok(())
}

/// Gives exactly the announced number of bytes, as headers are written before the data.
struct Exact<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        if want == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::other("the file became shorter while it was being read"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

impl<W: Write> Sink for tar::Builder<W> {
    fn dir(&mut self, name: &Path, m: &Metadata) -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_metadata(m);
        self.append_data(&mut h, name, io::empty()).map_err(bad)
    }

    fn symlink(&mut self, name: &Path, to: &Path, m: &Metadata) -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_metadata(m);
        h.set_size(0);
        self.append_link(&mut h, name, to).map_err(bad)
    }

    fn file(&mut self, name: &Path, data: &mut dyn Read, m: &Metadata) -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_metadata(m);
        self.append_data(&mut h, name, data).map_err(bad)
    }
}

fn zip_options(m: &Metadata) -> zip::write::FullFileOptions<'static, 'static> {
    let mut o = zip::write::FullFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(m.mode() & 0o777)
        .large_file(m.len() >= u32::MAX as u64);
    let date = local_tm(m.mtime()).and_then(|t| {
        zip::DateTime::from_date_and_time(
            u16::try_from(t.tm_year + 1900).ok()?,
            t.tm_mon as u8 + 1,
            t.tm_mday as u8,
            t.tm_hour as u8,
            t.tm_min as u8,
            (t.tm_sec as u8).min(59),
        )
        .ok()
    });
    if let Some(d) = date {
        o = o.last_modified_time(d);
    }
    if let Ok(t) = i32::try_from(m.mtime()) {
        if let Ok(with) = o.clone().with_extended_timestamp(Some(t as u32), None, None) {
            o = with;
        }
    }
    o
}

impl<W: Write + Seek> Sink for zip::ZipWriter<W> {
    fn dir(&mut self, name: &Path, m: &Metadata) -> Result<()> {
        self.add_directory(name.to_string_lossy(), zip_options(m)).map_err(bad)
    }

    fn symlink(&mut self, name: &Path, to: &Path, m: &Metadata) -> Result<()> {
        self.add_symlink(name.to_string_lossy(), to.to_string_lossy(), zip_options(m))
            .map_err(bad)
    }

    fn file(&mut self, name: &Path, data: &mut dyn Read, m: &Metadata) -> Result<()> {
        self.start_file(name.to_string_lossy(), zip_options(m)).map_err(bad)?;
        io::copy(data, self).map_err(bad)?;
        Ok(())
    }
}

// src/fs/archive.rs — Pure Rust inline archive reader & safe extractor (.zip, .tar, .tar.gz, .tgz)
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use crc32fast::Hasher;
use flate2::read::{DeflateDecoder, GzDecoder};

use crate::error::{Result, ThunderError};
use crate::fs::mime::{guess_mime_fast, icon_name_for};
use crate::fs::{FileEntry, FileKind};

#[derive(Debug, Clone)]
pub struct ArchiveItem {
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_ts: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
}

pub fn detect_archive_format(path: &Path) -> Option<ArchiveFormat> {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    if lower.ends_with(".zip") {
        Some(ArchiveFormat::Zip)
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Some(ArchiveFormat::TarGz)
    } else if lower.ends_with(".tar") {
        Some(ArchiveFormat::Tar)
    } else {
        None
    }
}

/// Validates an archive entry path against directory traversal (`..`, absolute paths, NUL).
pub fn sanitize_archive_path(raw: &str) -> Result<PathBuf> {
    if raw.contains('\0') {
        return Err(ThunderError::ArchiveTraversal(raw.into()));
    }
    let normalized = raw.replace('\\', "/");
    let p = Path::new(&normalized);
    if p.is_absolute() {
        return Err(ThunderError::ArchiveTraversal(raw.into()));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ThunderError::ArchiveTraversal(raw.into()));
            }
        }
    }
    Ok(clean)
}

/// Lists direct children of `inner_dir` inside an archive as virtual `FileEntry` items.
pub async fn list_archive_dir(archive_path: PathBuf, inner_dir: String) -> Result<Vec<FileEntry>> {
    tokio::task::spawn_blocking(move || list_archive_dir_sync(&archive_path, &inner_dir))
        .await
        .map_err(|e| ThunderError::Archive(e.to_string()))?
}

pub fn list_archive_dir_sync(archive_path: &Path, inner_dir: &str) -> Result<Vec<FileEntry>> {
    let items = list_archive_all_sync(archive_path)?;
    let prefix = inner_dir.trim_matches('/');
    let prefix_slash = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };

    let mut children: BTreeMap<String, FileEntry> = BTreeMap::new();

    for item in items {
        let norm = item.path.trim_start_matches("./").trim_end_matches('/');
        if norm.is_empty() {
            continue;
        }
        let rel = if prefix_slash.is_empty() {
            norm
        } else if let Some(rest) = norm.strip_prefix(&prefix_slash) {
            rest
        } else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }

        let (child_name, is_sub_dir) = match rel.split_once('/') {
            Some((first, _)) => (first.to_string(), true),
            None => (rel.to_string(), item.is_dir),
        };

        let full_virtual = if prefix_slash.is_empty() {
            child_name.clone()
        } else {
            format!("{prefix_slash}{child_name}")
        };

        let entry = children.entry(child_name.clone()).or_insert_with(|| {
            let kind = if is_sub_dir {
                FileKind::Directory
            } else {
                FileKind::ArchiveEntry
            };
            let mime = guess_mime_fast(&child_name, kind).to_string();
            let icon_name = icon_name_for(&mime, kind, false).to_string();
            FileEntry {
                name: child_name.clone(),
                path: PathBuf::from(&full_virtual),
                kind,
                is_dir: is_sub_dir,
                size_bytes: if is_sub_dir { 0 } else { item.size_bytes },
                modified_ts: item.modified_ts,
                mode: if is_sub_dir { 0o755 } else { 0o644 },
                mime,
                icon_name,
                symlink_target: None,
                is_hidden: child_name.starts_with('.'),
                is_executable: false,
            }
        });

        if !is_sub_dir && !entry.is_dir {
            entry.size_bytes = item.size_bytes;
            entry.modified_ts = item.modified_ts;
        }
    }

    Ok(children.into_values().collect())
}

pub fn list_archive_all_sync(archive_path: &Path) -> Result<Vec<ArchiveItem>> {
    match detect_archive_format(archive_path) {
        Some(ArchiveFormat::Zip) => list_zip(archive_path),
        Some(ArchiveFormat::Tar) => {
            let f = std::fs::File::open(archive_path)
                .map_err(|e| ThunderError::from_io(archive_path, e))?;
            list_tar_reader(f)
        }
        Some(ArchiveFormat::TarGz) => {
            let f = std::fs::File::open(archive_path)
                .map_err(|e| ThunderError::from_io(archive_path, e))?;
            list_tar_reader(GzDecoder::new(f))
        }
        None => Err(ThunderError::Archive(format!(
            "Unsupported archive format: {}",
            archive_path.display()
        ))),
    }
}

/// Safely extracts an archive into `dest_dir`, rejecting any traversal entry.
pub async fn extract_archive(archive_path: PathBuf, dest_dir: PathBuf) -> Result<usize> {
    tokio::task::spawn_blocking(move || extract_archive_sync(&archive_path, &dest_dir))
        .await
        .map_err(|e| ThunderError::Archive(e.to_string()))?
}

pub fn extract_archive_sync(archive_path: &Path, dest_dir: &Path) -> Result<usize> {
    std::fs::create_dir_all(dest_dir).map_err(|e| ThunderError::from_io(dest_dir, e))?;
    match detect_archive_format(archive_path) {
        Some(ArchiveFormat::Zip) => extract_zip(archive_path, dest_dir),
        Some(ArchiveFormat::Tar) => {
            let f = std::fs::File::open(archive_path)
                .map_err(|e| ThunderError::from_io(archive_path, e))?;
            extract_tar_reader(f, dest_dir)
        }
        Some(ArchiveFormat::TarGz) => {
            let f = std::fs::File::open(archive_path)
                .map_err(|e| ThunderError::from_io(archive_path, e))?;
            extract_tar_reader(GzDecoder::new(f), dest_dir)
        }
        None => Err(ThunderError::Archive(format!(
            "Unsupported archive format: {}",
            archive_path.display()
        ))),
    }
}

// ---------------------------------------------------------------------------
// ZIP reader (Central Directory + Stored/Deflate + CRC32 verification)
// ---------------------------------------------------------------------------

struct ZipCdEntry {
    name: String,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
    is_dir: bool,
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn parse_zip_cd<R: Read + Seek>(r: &mut R) -> Result<Vec<ZipCdEntry>> {
    let len = r
        .seek(SeekFrom::End(0))
        .map_err(|e| ThunderError::Archive(e.to_string()))?;
    let search_len = len.min(65_557) as usize;
    r.seek(SeekFrom::End(-(search_len as i64)))
        .map_err(|e| ThunderError::Archive(e.to_string()))?;
    let mut tail = vec![0u8; search_len];
    r.read_exact(&mut tail)
        .map_err(|e| ThunderError::Archive(e.to_string()))?;

    let eocd_pos = tail
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .ok_or_else(|| ThunderError::Archive("Missing ZIP End of Central Directory".into()))?;
    if eocd_pos + 22 > tail.len() {
        return Err(ThunderError::Archive("Truncated ZIP EOCD".into()));
    }

    let entry_count = read_u16_le(&tail, eocd_pos + 10) as usize;
    let cd_size = read_u32_le(&tail, eocd_pos + 12) as usize;
    let cd_offset = read_u32_le(&tail, eocd_pos + 16) as u64;

    r.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| ThunderError::Archive(e.to_string()))?;
    let mut cd = vec![0u8; cd_size];
    r.read_exact(&mut cd)
        .map_err(|e| ThunderError::Archive(e.to_string()))?;

    let mut entries = Vec::with_capacity(entry_count);
    let mut off = 0usize;
    for _ in 0..entry_count {
        if off + 46 > cd.len() || &cd[off..off + 4] != b"PK\x01\x02" {
            return Err(ThunderError::Archive("Corrupt ZIP central directory".into()));
        }
        let method = read_u16_le(&cd, off + 10);
        let crc32 = read_u32_le(&cd, off + 16);
        let compressed_size = read_u32_le(&cd, off + 20) as u64;
        let uncompressed_size = read_u32_le(&cd, off + 24) as u64;
        let name_len = read_u16_le(&cd, off + 28) as usize;
        let extra_len = read_u16_le(&cd, off + 30) as usize;
        let comment_len = read_u16_le(&cd, off + 32) as usize;
        let local_header_offset = read_u32_le(&cd, off + 42) as u64;

        let name_end = off + 46 + name_len;
        if name_end > cd.len() {
            return Err(ThunderError::Archive("Truncated ZIP filename".into()));
        }
        let name = String::from_utf8_lossy(&cd[off + 46..name_end]).into_owned();
        let is_dir = name.ends_with('/');

        entries.push(ZipCdEntry {
            name,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
            is_dir,
        });
        off = name_end + extra_len + comment_len;
    }

    Ok(entries)
}

fn list_zip(path: &Path) -> Result<Vec<ArchiveItem>> {
    let mut f = std::fs::File::open(path).map_err(|e| ThunderError::from_io(path, e))?;
    let cd = parse_zip_cd(&mut f)?;
    Ok(cd
        .into_iter()
        .map(|e| ArchiveItem {
            path: e.name,
            is_dir: e.is_dir,
            size_bytes: e.uncompressed_size,
            modified_ts: 0,
        })
        .collect())
}

fn extract_zip(path: &Path, dest_dir: &Path) -> Result<usize> {
    let mut f = std::fs::File::open(path).map_err(|e| ThunderError::from_io(path, e))?;
    let cd = parse_zip_cd(&mut f)?;
    let mut extracted = 0usize;

    for e in cd {
        let rel = sanitize_archive_path(&e.name)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dest_dir.join(&rel);
        if e.is_dir {
            std::fs::create_dir_all(&target).map_err(|er| ThunderError::from_io(&target, er))?;
            extracted += 1;
            continue;
        }

        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|er| ThunderError::from_io(parent, er))?;
        }

        f.seek(SeekFrom::Start(e.local_header_offset))
            .map_err(|er| ThunderError::Archive(er.to_string()))?;
        let mut lfh = [0u8; 30];
        f.read_exact(&mut lfh)
            .map_err(|er| ThunderError::Archive(er.to_string()))?;
        if &lfh[..4] != b"PK\x03\x04" {
            return Err(ThunderError::Archive("Invalid ZIP local header".into()));
        }
        let name_len = read_u16_le(&lfh, 26) as u64;
        let extra_len = read_u16_le(&lfh, 28) as u64;
        f.seek(SeekFrom::Current((name_len + extra_len) as i64))
            .map_err(|er| ThunderError::Archive(er.to_string()))?;

        let mut comp = vec![0u8; e.compressed_size as usize];
        f.read_exact(&mut comp)
            .map_err(|er| ThunderError::Archive(er.to_string()))?;

        let raw = match e.method {
            0 => comp,
            8 => {
                let mut dec = DeflateDecoder::new(Cursor::new(comp));
                let mut out = Vec::with_capacity(e.uncompressed_size as usize);
                dec.read_to_end(&mut out)
                    .map_err(|er| ThunderError::Archive(format!("Deflate error: {er}")))?;
                out
            }
            m => {
                return Err(ThunderError::Archive(format!(
                    "Unsupported ZIP compression method: {m}"
                )))
            }
        };

        let mut hasher = Hasher::new();
        hasher.update(&raw);
        let actual_crc = hasher.finalize();
        if actual_crc != e.crc32 {
            return Err(ThunderError::Archive(format!(
                "CRC32 mismatch for {} (expected {:08x}, got {:08x})",
                e.name, e.crc32, actual_crc
            )));
        }

        std::fs::write(&target, &raw).map_err(|er| ThunderError::from_io(&target, er))?;
        extracted += 1;
    }

    Ok(extracted)
}

// ---------------------------------------------------------------------------
// TAR / ustar / PAX reader & extractor
// ---------------------------------------------------------------------------

fn read_octal(field: &[u8]) -> u64 {
    let s = std::str::from_utf8(field)
        .unwrap_or("")
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    u64::from_str_radix(s, 8).unwrap_or(0)
}

fn cstr_field(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = r
            .read(&mut buf[filled..])
            .map_err(|e| ThunderError::Archive(e.to_string()))?;
        if n == 0 {
            return if filled == 0 {
                Ok(false)
            } else {
                Err(ThunderError::Archive("Unexpected EOF in TAR stream".into()))
            };
        }
        filled += n;
    }
    Ok(true)
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(data).ok()?;
    for line in s.lines() {
        if let Some((_, kv)) = line.split_once(' ') {
            if let Some(val) = kv.strip_prefix("path=") {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn skip_bytes<R: Read>(r: &mut R, mut remaining: u64) -> Result<()> {
    let mut sink = [0u8; 4096];
    while remaining > 0 {
        let chunk = (remaining as usize).min(sink.len());
        let n = r
            .read(&mut sink[..chunk])
            .map_err(|e| ThunderError::Archive(e.to_string()))?;
        if n == 0 {
            break;
        }
        remaining -= n as u64;
    }
    Ok(())
}

fn list_tar_reader<R: Read>(mut r: R) -> Result<Vec<ArchiveItem>> {
    let mut header = [0u8; 512];
    let mut items = Vec::new();
    let mut pax_path: Option<String> = None;

    while read_exact_or_eof(&mut r, &mut header)? {
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let size = read_octal(&header[124..136]);
        let mtime = read_octal(&header[136..148]) as i64;
        let typeflag = header[156];
        let pad = (512 - (size % 512)) % 512;

        if typeflag == b'x' {
            let mut pax_buf = vec![0u8; size as usize];
            if size > 0 {
                r.read_exact(&mut pax_buf)
                    .map_err(|e| ThunderError::Archive(e.to_string()))?;
            }
            skip_bytes(&mut r, pad)?;
            pax_path = parse_pax_path(&pax_buf);
            continue;
        }

        let base_name = cstr_field(&header[0..100]);
        let prefix = cstr_field(&header[345..500]);
        let full_name = if let Some(p) = pax_path.take() {
            p
        } else if !prefix.is_empty() {
            format!("{prefix}/{base_name}")
        } else {
            base_name
        };

        let is_dir = typeflag == b'5' || full_name.ends_with('/');
        if !full_name.is_empty() {
            items.push(ArchiveItem {
                path: full_name,
                is_dir,
                size_bytes: size,
                modified_ts: mtime,
            });
        }
        skip_bytes(&mut r, size + pad)?;
    }

    Ok(items)
}

fn extract_tar_reader<R: Read>(mut r: R, dest_dir: &Path) -> Result<usize> {
    let mut header = [0u8; 512];
    let mut extracted = 0usize;
    let mut pax_path: Option<String> = None;

    while read_exact_or_eof(&mut r, &mut header)? {
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let size = read_octal(&header[124..136]);
        let typeflag = header[156];
        let pad = (512 - (size % 512)) % 512;

        if typeflag == b'x' {
            let mut pax_buf = vec![0u8; size as usize];
            if size > 0 {
                r.read_exact(&mut pax_buf)
                    .map_err(|e| ThunderError::Archive(e.to_string()))?;
            }
            skip_bytes(&mut r, pad)?;
            pax_path = parse_pax_path(&pax_buf);
            continue;
        }

        let base_name = cstr_field(&header[0..100]);
        let prefix = cstr_field(&header[345..500]);
        let full_name = if let Some(p) = pax_path.take() {
            p
        } else if !prefix.is_empty() {
            format!("{prefix}/{base_name}")
        } else {
            base_name
        };

        let rel = sanitize_archive_path(&full_name)?;
        if rel.as_os_str().is_empty() {
            skip_bytes(&mut r, size + pad)?;
            continue;
        }

        let target = dest_dir.join(&rel);
        if typeflag == b'5' || full_name.ends_with('/') {
            std::fs::create_dir_all(&target).map_err(|e| ThunderError::from_io(&target, e))?;
            skip_bytes(&mut r, size + pad)?;
            extracted += 1;
            continue;
        }

        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ThunderError::from_io(parent, e))?;
        }
        let mut out =
            std::fs::File::create(&target).map_err(|e| ThunderError::from_io(&target, e))?;
        let mut remaining = size;
        let mut buf = [0u8; 8192];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            r.read_exact(&mut buf[..want])
                .map_err(|e| ThunderError::Archive(e.to_string()))?;
            std::io::Write::write_all(&mut out, &buf[..want])
                .map_err(|e| ThunderError::from_io(&target, e))?;
            remaining -= want as u64;
        }
        skip_bytes(&mut r, pad)?;
        extracted += 1;
    }

    Ok(extracted)
}

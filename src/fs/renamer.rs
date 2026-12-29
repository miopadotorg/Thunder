// src/fs/renamer.rs — Bulk Renamer with regex, numbering, case, pure-Rust EXIF/media tags,
// live diff preview, collision detection, and cyclic-safe two-phase execution.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use regex::RegexBuilder;

use crate::error::{Result, ThunderError};
use crate::fs::util::{io_for_rename, rename_noreplace, temp_sibling};
use crate::fs::{format_timestamp, FileEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseTransform {
    Keep,
    Lower,
    Upper,
    Title,
    Snake,
    Kebab,
}

#[derive(Debug, Clone)]
pub struct RenameRule {
    pub find_pattern: String,
    pub replace_with: String,
    pub use_regex: bool,
    pub case_insensitive: bool,
    pub replace_all: bool,
    /// Optional full-name template using `{name}`, `{ext}`, `{num}`, `{mtime}`,
    /// `{exif.date}`, `{exif.make}`, `{exif.model}`, `{img.width}`, `{img.height}`.
    pub template: String,
    pub num_start: i64,
    pub num_step: i64,
    pub num_pad: usize,
    pub case_transform: CaseTransform,
}

impl Default for RenameRule {
    fn default() -> Self {
        Self {
            find_pattern: String::new(),
            replace_with: String::new(),
            use_regex: true,
            case_insensitive: false,
            replace_all: true,
            template: String::new(),
            num_start: 1,
            num_step: 1,
            num_pad: 3,
            case_transform: CaseTransform::Keep,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameStatus {
    Unchanged,
    Ready,
    Collision,
    Invalid,
}

impl RenameStatus {
    pub fn label(self) -> &'static str {
        match self {
            RenameStatus::Unchanged => "Unchanged",
            RenameStatus::Ready => "Ready",
            RenameStatus::Collision => "Collision",
            RenameStatus::Invalid => "Invalid",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RenamePreview {
    pub original_path: PathBuf,
    pub original_name: String,
    pub new_name: String,
    pub new_path: PathBuf,
    pub status: RenameStatus,
}

#[derive(Debug, Clone, Default)]
pub struct MediaMetadata {
    pub exif_date: Option<String>,
    pub exif_make: Option<String>,
    pub exif_model: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Computes live rename diff previews for `entries` without touching the filesystem.
pub fn preview_renames(entries: &[FileEntry], rule: &RenameRule) -> Result<Vec<RenamePreview>> {
    let compiled_regex = if !rule.find_pattern.is_empty() && rule.use_regex {
        Some(
            RegexBuilder::new(&rule.find_pattern)
                .case_insensitive(rule.case_insensitive)
                .build()?,
        )
    } else {
        None
    };

    let mut previews = Vec::with_capacity(entries.len());
    let mut target_counts: HashMap<PathBuf, usize> = HashMap::new();

    for (idx, entry) in entries.iter().enumerate() {
        let num = rule
            .num_start
            .saturating_add((idx as i64).saturating_mul(rule.num_step));
        let num_str = format!("{num:0width$}", width = rule.num_pad.clamp(1, 20));

        let (stem, ext) = split_stem_ext(&entry.name, entry.is_dir);
        let mut base = if !rule.template.trim().is_empty() {
            let wants_media = rule.template.contains("{exif.") || rule.template.contains("{img.");
            let meta = if wants_media && !entry.is_dir {
                read_media_metadata(&entry.path)
            } else {
                MediaMetadata::default()
            };
            expand_template(&rule.template, &stem, &ext, &num_str, entry.modified_ts, &meta)
        } else {
            entry.name.clone()
        };

        if !rule.find_pattern.is_empty() {
            if let Some(re) = &compiled_regex {
                base = if rule.replace_all {
                    re.replace_all(&base, rule.replace_with.as_str()).into_owned()
                } else {
                    re.replace(&base, rule.replace_with.as_str()).into_owned()
                };
            } else if rule.case_insensitive {
                base = replace_ascii_ci(&base, &rule.find_pattern, &rule.replace_with, rule.replace_all);
            } else if rule.replace_all {
                base = base.replace(&rule.find_pattern, &rule.replace_with);
            } else {
                base = base.replacen(&rule.find_pattern, &rule.replace_with, 1);
            }
        }

        // Apply case transform to stem while preserving extension unless template overrode it.
        if rule.case_transform != CaseTransform::Keep {
            let (s, e) = split_stem_ext(&base, entry.is_dir);
            let transformed = apply_case(&s, rule.case_transform);
            base = if e.is_empty() {
                transformed
            } else {
                format!("{transformed}.{e}")
            };
        }

        let parent = entry.path.parent().unwrap_or_else(|| Path::new("/"));
        let new_path = parent.join(&base);
        let status = if !is_valid_name(&base) {
            RenameStatus::Invalid
        } else if base == entry.name {
            RenameStatus::Unchanged
        } else {
            *target_counts.entry(new_path.clone()).or_insert(0) += 1;
            RenameStatus::Ready
        };

        previews.push(RenamePreview {
            original_path: entry.path.clone(),
            original_name: entry.name.clone(),
            new_name: base,
            new_path,
            status,
        });
    }

    // A target is free if nothing is there, or if its current owner is itself being renamed away.
    // Marking one row can block another that relied on it, so repeat until nothing changes.
    let mut leaving: HashSet<PathBuf> = previews
        .iter()
        .filter(|p| p.status == RenameStatus::Ready)
        .map(|p| p.original_path.clone())
        .collect();
    loop {
        let mut changed = false;
        for p in previews.iter_mut().filter(|p| p.status == RenameStatus::Ready) {
            let duplicate = target_counts.get(&p.new_path).copied().unwrap_or(0) > 1;
            if duplicate || (!leaving.contains(&p.new_path) && target_taken(p)) {
                p.status = RenameStatus::Collision;
                leaving.remove(&p.original_path);
                changed = true;
            }
        }
        if !changed {
            return Ok(previews);
        }
    }
}

/// On case-insensitive disks `a.txt` → `A.txt` finds itself; that is not a collision.
fn target_taken(p: &RenamePreview) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(there) = std::fs::symlink_metadata(&p.new_path) else {
        return false;
    };
    let case_only = p.new_name.to_lowercase() == p.original_name.to_lowercase();
    let same = std::fs::symlink_metadata(&p.original_path)
        .is_ok_and(|m| (m.dev(), m.ino()) == (there.dev(), there.ino()));
    !(case_only && same)
}

/// A name that can be used for one directory entry on Linux.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains(['/', '\0']) && name != "." && name != ".."
}

/// Executes ready renames so that cyclic swaps (`a.txt <-> b.txt`) and case-only renames work.
pub async fn execute_renames(previews: Vec<RenamePreview>) -> Result<usize> {
    tokio::task::spawn_blocking(move || execute_renames_sync(&previews))
        .await
        .map_err(|e| ThunderError::Op(e.to_string()))?
}

/// `(old, new)` pairs that a preview would rename, or an error if any row cannot be renamed.
pub fn ready_pairs(previews: &[RenamePreview]) -> Result<Vec<(PathBuf, PathBuf)>> {
    if let Some(p) = previews
        .iter()
        .find(|p| matches!(p.status, RenameStatus::Collision | RenameStatus::Invalid))
    {
        return Err(ThunderError::Op(format!(
            "Cannot rename {} to “{}”: {}",
            p.original_name,
            p.new_name,
            p.status.label().to_lowercase()
        )));
    }
    Ok(previews
        .iter()
        .filter(|p| p.status == RenameStatus::Ready)
        .map(|p| (p.original_path.clone(), p.new_path.clone()))
        .collect())
}

pub fn execute_renames_sync(previews: &[RenamePreview]) -> Result<usize> {
    let pairs = ready_pairs(previews)?;
    rename_pairs(&pairs)?;
    Ok(pairs.len())
}

/// Renames all pairs or none. Every file first moves to a temporary name so targets may overlap
/// sources; any failure, such as a target that appeared meanwhile, puts everything back.
pub fn rename_pairs(pairs: &[(PathBuf, PathBuf)]) -> Result<()> {
    // `(original, where it is now)`
    let mut moved: Vec<(&Path, PathBuf)> = Vec::with_capacity(pairs.len());
    let roll_back = |moved: &[(&Path, PathBuf)]| {
        // Renamed files step back to their temporary names first, because their final names may be
        // the original names of others.
        let staged: Vec<(&Path, PathBuf)> = moved
            .iter()
            .map(|(orig, cur)| {
                let tmp = temp_sibling(cur);
                match rename_noreplace(cur, &tmp) {
                    Ok(()) => (*orig, tmp),
                    Err(_) => (*orig, cur.clone()),
                }
            })
            .collect();
        for (orig, cur) in staged {
            let _ = rename_noreplace(&cur, orig);
        }
    };

    for (from, _) in pairs {
        let tmp = temp_sibling(from);
        if let Err(e) = rename_noreplace(from, &tmp) {
            roll_back(&moved);
            return Err(ThunderError::from_io(from, e));
        }
        moved.push((from, tmp));
    }
    for (i, (from, to)) in pairs.iter().enumerate() {
        let tmp = moved[i].1.clone();
        if let Err(e) = rename_noreplace(&tmp, to) {
            roll_back(&moved);
            return Err(io_for_rename(from, to, e));
        }
        moved[i].1 = to.clone();
    }
    Ok(())
}

fn split_stem_ext(name: &str, is_dir: bool) -> (String, String) {
    if is_dir || name.starts_with('.') && !name[1..].contains('.') {
        return (name.to_string(), String::new());
    }
    match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), e.to_string()),
        _ => (name.to_string(), String::new()),
    }
}

fn expand_template(
    template: &str,
    stem: &str,
    ext: &str,
    num: &str,
    mtime_ts: i64,
    meta: &MediaMetadata,
) -> String {
    let mtime = format_timestamp(mtime_ts).replace(':', "-").replace(' ', "_");
    // Values from file metadata may contain slashes, which cannot be part of a name.
    let tag = |v: &Option<String>| v.as_deref().unwrap_or("").replace('/', "-");
    let num_of = |v: Option<u32>| v.map(|n| n.to_string()).unwrap_or_default();

    // One pass, so placeholder-like text inside the original name is left alone.
    let mut out = String::with_capacity(template.len() + stem.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find('}') else { break };
        let value = match &rest[..=close] {
            "{name}" => stem.to_string(),
            "{ext}" => ext.to_string(),
            "{num}" => num.to_string(),
            "{mtime}" => mtime.clone(),
            "{exif.date}" => tag(&meta.exif_date),
            "{exif.make}" => tag(&meta.exif_make),
            "{exif.model}" => tag(&meta.exif_model),
            "{img.width}" => num_of(meta.width),
            "{img.height}" => num_of(meta.height),
            _ => {
                out.push('{');
                rest = &rest[1..];
                continue;
            }
        };
        out.push_str(&value);
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    // Avoid trailing dot if `{ext}` was empty.
    if ext.is_empty() && out.ends_with('.') && template.ends_with(".{ext}") {
        out.pop();
    }
    out
}

fn replace_ascii_ci(text: &str, pat: &str, rep: &str, all: bool) -> String {
    let lower_text = text.to_ascii_lowercase();
    let lower_pat = pat.to_ascii_lowercase();
    if lower_pat.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    while let Some(rel) = lower_text[pos..].find(&lower_pat) {
        let abs = pos + rel;
        out.push_str(&text[pos..abs]);
        out.push_str(rep);
        pos = abs + pat.len();
        if !all {
            break;
        }
    }
    out.push_str(&text[pos..]);
    out
}

pub fn apply_case(text: &str, mode: CaseTransform) -> String {
    match mode {
        CaseTransform::Keep => text.to_string(),
        CaseTransform::Lower => text.to_lowercase(),
        CaseTransform::Upper => text.to_uppercase(),
        CaseTransform::Title => {
            let mut out = String::with_capacity(text.len());
            let mut cap_next = true;
            for ch in text.chars() {
                if ch.is_alphanumeric() {
                    if cap_next {
                        out.extend(ch.to_uppercase());
                        cap_next = false;
                    } else {
                        out.extend(ch.to_lowercase());
                    }
                } else {
                    out.push(ch);
                    cap_next = true;
                }
            }
            out
        }
        CaseTransform::Snake => split_words(text).join("_").to_lowercase(),
        CaseTransform::Kebab => split_words(text).join("-").to_lowercase(),
    }
}

fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in text.chars() {
        if matches!(ch, ' ' | '_' | '-' | '.') {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        } else if ch.is_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
            cur.push(ch);
            prev_lower = false;
        } else {
            cur.push(ch);
            prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

// ---------------------------------------------------------------------------
// Pure-Rust JPEG EXIF (APP1 TIFF IFD0 + ExifIFD) & PNG/JPEG dimension reader
// ---------------------------------------------------------------------------

pub fn read_media_metadata(path: &Path) -> MediaMetadata {
    use std::io::Read;
    // Opening a FIFO or device would block or have side effects.
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return MediaMetadata::default();
    }
    let Ok(f) = std::fs::File::open(path) else {
        return MediaMetadata::default();
    };
    // Camera files often carry a large embedded preview before the size marker.
    let mut buf = Vec::new();
    if f.take(512 * 1024).read_to_end(&mut buf).is_err() {
        return MediaMetadata::default();
    }
    parse_media_metadata_bytes(&buf)
}

pub fn parse_media_metadata_bytes(data: &[u8]) -> MediaMetadata {
    let mut meta = MediaMetadata::default();
    // PNG IHDR dimensions
    if data.len() >= 24 && &data[..8] == b"\x89PNG\r\n\x1a\n" && &data[12..16] == b"IHDR" {
        meta.width = Some(u32::from_be_bytes([data[16], data[17], data[18], data[19]]));
        meta.height = Some(u32::from_be_bytes([data[20], data[21], data[22], data[23]]));
        return meta;
    }
    // JPEG markers
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        let mut i = 2usize;
        while i + 4 <= data.len() {
            if data[i] != 0xFF {
                break;
            }
            let marker = data[i + 1];
            i += 2;
            if marker == 0xDA || marker == 0xD9 {
                break;
            }
            let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > data.len() {
                break;
            }
            let seg = &data[i + 2..i + seg_len];
            // APP1 Exif
            if marker == 0xE1 && seg.len() > 6 && &seg[..6] == b"Exif\0\0" {
                parse_tiff_exif(&seg[6..], &mut meta);
            }
            // SOF0 / SOF2 dimensions
            if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) && seg.len() >= 5 {
                meta.height = Some(u16::from_be_bytes([seg[1], seg[2]]) as u32);
                meta.width = Some(u16::from_be_bytes([seg[3], seg[4]]) as u32);
            }
            i += seg_len;
        }
    }
    meta
}

fn parse_tiff_exif(tiff: &[u8], out: &mut MediaMetadata) {
    if tiff.len() < 8 {
        return;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = tiff.get(o..o + 2)?;
        Some(if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = tiff.get(o..o + 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };

    let ifd0_off = match u32_at(4) {
        Some(o) => o as usize,
        None => return,
    };
    let mut exif_ifd_off = None;
    parse_ifd(tiff, ifd0_off, u16_at, u32_at, &mut |tag, val_str, raw_u32| {
        match tag {
            0x010F => out.exif_make = Some(val_str),
            0x0110 => out.exif_model = Some(val_str),
            0x0132 if out.exif_date.is_none() => {
                out.exif_date = Some(val_str.replace(':', "-").replace(' ', "_"))
            }
            0x8769 => exif_ifd_off = Some(raw_u32 as usize),
            _ => {}
        }
    });

    if let Some(off) = exif_ifd_off {
        parse_ifd(tiff, off, u16_at, u32_at, &mut |tag, val_str, _| {
            if tag == 0x9003 {
                out.exif_date = Some(val_str.replace(':', "-").replace(' ', "_"));
            }
        });
    }
}

fn parse_ifd(
    tiff: &[u8],
    offset: usize,
    u16_at: impl Fn(usize) -> Option<u16>,
    u32_at: impl Fn(usize) -> Option<u32>,
    cb: &mut impl FnMut(u16, String, u32),
) {
    let Some(count) = u16_at(offset) else {
        return;
    };
    for idx in 0..count as usize {
        let entry = offset + 2 + idx * 12;
        let (Some(tag), Some(dtype), Some(dcount)) =
            (u16_at(entry), u16_at(entry + 2), u32_at(entry + 4))
        else {
            break;
        };
        let val_field = entry + 8;
        let raw_u32 = u32_at(val_field).unwrap_or(0);
        if dtype == 2 && dcount > 0 {
            let start = if dcount <= 4 { val_field } else { raw_u32 as usize };
            let end = start.saturating_add(dcount as usize);
            if end <= tiff.len() {
                let s = String::from_utf8_lossy(&tiff[start..end])
                    .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                    .to_string();
                cb(tag, s, raw_u32);
            }
        } else {
            cb(tag, String::new(), raw_u32);
        }
    }
}

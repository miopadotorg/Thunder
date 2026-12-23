// src/fs/thumbnail.rs — CPU-throttled, sandboxed Freedesktop Thumbnail Managing Standard engine
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use image::imageops::FilterType;
use image::{ImageFormat, ImageReader};
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use tokio::sync::Semaphore;

use crate::error::{Result, ThunderError};

const URI_ENCODE_SET: &AsciiSet = &CONTROLS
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
pub struct ThumbnailConfig {
    pub cache_root: PathBuf,
    pub enabled: bool,
    pub max_file_bytes: u64,
    pub max_dimension: u32,
    pub max_workers: usize,
    pub target_size: u32,
}

impl Default for ThumbnailConfig {
    fn default() -> Self {
        Self {
            cache_root: dirs::cache_dir()
                .unwrap_or_else(|| PathBuf::from("/tmp/.cache"))
                .join("thumbnails"),
            enabled: true,
            max_file_bytes: 32 * 1024 * 1024,
            max_dimension: 8192,
            max_workers: 2,
            target_size: 128,
        }
    }
}

/// Decoded RGBA8 thumbnail bytes returned to the UI thread for zero-I/O `gdk::MemoryTexture`.
#[derive(Debug, Clone)]
pub struct ThumbnailImage {
    pub source_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub cache_hit: bool,
}

pub struct ThumbnailEngine {
    cfg: ThumbnailConfig,
    limiter: Arc<Semaphore>,
}

impl ThumbnailEngine {
    pub fn new(cfg: ThumbnailConfig) -> Self {
        let workers = cfg.max_workers.clamp(1, 4);
        Self {
            cfg,
            limiter: Arc::new(Semaphore::new(workers)),
        }
    }

    pub fn cache_path_for(&self, source: &Path) -> PathBuf {
        let uri = file_uri_for(source);
        let digest = md5_hex(uri.as_bytes());
        self.cfg.cache_root.join("normal").join(format!("{digest}.png"))
    }

    /// Generates or loads a cached thumbnail without blocking the UI thread.
    /// Worker threads lower their scheduling priority via `nice` (`PRIO_PROCESS`, 10).
    pub async fn request(&self, source: PathBuf) -> Result<ThumbnailImage> {
        if !self.cfg.enabled {
            return Err(ThunderError::Thumbnail("Thumbnails disabled".into()));
        }
        let permit = self
            .limiter
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ThunderError::Cancelled)?;

        let cfg = self.cfg.clone();
        let cache_path = self.cache_path_for(&source);

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // Lower worker priority so thumbnail decoding never stutters the compositor/UI.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            }
            load_or_generate_sync(&source, &cache_path, &cfg)
        })
        .await
        .map_err(|e| ThunderError::Thumbnail(e.to_string()))?
    }
}

fn load_or_generate_sync(
    source: &Path,
    cache_path: &Path,
    cfg: &ThumbnailConfig,
) -> Result<ThumbnailImage> {
    let src_meta = std::fs::metadata(source).map_err(|e| ThunderError::from_io(source, e))?;
    if !src_meta.is_file() {
        return Err(ThunderError::Thumbnail("Not a regular file".into()));
    }
    if src_meta.len() > cfg.max_file_bytes {
        return Err(ThunderError::Thumbnail(format!(
            "File exceeds {} MiB limit",
            cfg.max_file_bytes / (1024 * 1024)
        )));
    }
    let src_mtime = src_meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Check Freedesktop cache hit (must be newer than source file).
    if let Ok(cache_meta) = std::fs::metadata(cache_path) {
        let cache_mtime = cache_meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if cache_mtime >= src_mtime {
            if let Ok(img) = image::open(cache_path) {
                let rgba = img.to_rgba8();
                return Ok(ThumbnailImage {
                    source_path: source.to_path_buf(),
                    width: rgba.width(),
                    height: rgba.height(),
                    rgba: rgba.into_raw(),
                    cache_hit: true,
                });
            }
        }
    }

    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let is_video = matches!(
        ext.as_str(),
        "mp4" | "m4v" | "mkv" | "webm" | "avi" | "mov" | "flv" | "wmv"
    );
    let is_pdf = ext == "pdf";

    let decoded = if is_video {
        generate_video_thumbnail(source, cfg.target_size)?
    } else if is_pdf {
        generate_pdf_thumbnail(source, cfg.target_size)?
    } else {
        // Header-only dimension check before decoding to guard against decompression bombs.
        let dims = ImageReader::open(source)
            .map_err(|e| ThunderError::Thumbnail(e.to_string()))?
            .with_guessed_format()
            .map_err(|e| ThunderError::Thumbnail(e.to_string()))?
            .into_dimensions()
            .map_err(|e| ThunderError::Thumbnail(e.to_string()))?;

        if dims.0 == 0
            || dims.1 == 0
            || dims.0 > cfg.max_dimension
            || dims.1 > cfg.max_dimension
        {
            return Err(ThunderError::Thumbnail(format!(
                "Image dimensions {}x{} exceed sandbox limit {}",
                dims.0, dims.1, cfg.max_dimension
            )));
        }

        ImageReader::open(source)
            .map_err(|e| ThunderError::Thumbnail(e.to_string()))?
            .with_guessed_format()
            .map_err(|e| ThunderError::Thumbnail(e.to_string()))?
            .decode()
            .map_err(|e| ThunderError::Thumbnail(e.to_string()))?
    };

    let thumb = decoded.resize(cfg.target_size, cfg.target_size, FilterType::Triangle);

    // Save atomically into Freedesktop cache directory.
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = cache_path.with_extension(format!("tmp.{}", std::process::id()));
    if thumb.save_with_format(&tmp, ImageFormat::Png).is_ok() {
        let _ = std::fs::rename(&tmp, cache_path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }

    let rgba = thumb.to_rgba8();
    Ok(ThumbnailImage {
        source_path: source.to_path_buf(),
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
        cache_hit: false,
    })
}

fn generate_video_thumbnail(source: &Path, target_size: u32) -> Result<image::DynamicImage> {
    let tmp_png = std::env::temp_dir().join(format!(
        "thunder-vthumb-{}-{}.png",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let size_arg = target_size.to_string();
    let ok = std::process::Command::new("ffmpegthumbnailer")
        .args(["-i"])
        .arg(source)
        .args(["-o"])
        .arg(&tmp_png)
        .args(["-s", &size_arg])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !ok {
        let _ = std::process::Command::new("ffmpeg")
            .args(["-y", "-ss", "00:00:01", "-i"])
            .arg(source)
            .args(["-frames:v", "1", "-vf", &format!("scale={target_size}:-1")])
            .arg(&tmp_png)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    let img = image::open(&tmp_png).map_err(|e| ThunderError::Thumbnail(e.to_string()));
    let _ = std::fs::remove_file(&tmp_png);
    img
}

fn generate_pdf_thumbnail(source: &Path, target_size: u32) -> Result<image::DynamicImage> {
    let stamp = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let prefix = std::env::temp_dir().join(format!(
        "thunder-pthumb-{}-{stamp}",
        std::process::id()
    ));
    let status = std::process::Command::new("pdftoppm")
        .args([
            "-png",
            "-singlefile",
            "-f",
            "1",
            "-l",
            "1",
            "-scale-to",
            &target_size.to_string(),
        ])
        .arg(source)
        .arg(&prefix)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| ThunderError::Thumbnail(e.to_string()))?;
    let png_path = prefix.with_extension("png");
    if !status.success() {
        let _ = std::fs::remove_file(&png_path);
        return Err(ThunderError::Thumbnail("pdftoppm failed".into()));
    }
    let img = image::open(&png_path).map_err(|e| ThunderError::Thumbnail(e.to_string()));
    let _ = std::fs::remove_file(&png_path);
    img
}

pub fn file_uri_for(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let encoded = utf8_percent_encode(&raw, URI_ENCODE_SET).to_string();
    format!("file://{encoded}")
}

// ---------------------------------------------------------------------------
// Compact pure-Rust RFC 1321 MD5 for Freedesktop thumbnail cache filenames
// ---------------------------------------------------------------------------

pub fn md5_hex(data: &[u8]) -> String {
    let digest = md5_digest(data);
    let mut s = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee,
        0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be,
        0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa,
        0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c,
        0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05,
        0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039,
        0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1,
        0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0): (u32, u32, u32, u32) =
        (0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476);

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

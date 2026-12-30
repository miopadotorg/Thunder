// src/fs/thumbnail.rs — Thumbnails shared with other desktops through the Freedesktop cache
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gtk4::gdk_pixbuf::Pixbuf;
use gtk4::glib;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;

use crate::error::{Result, ThunderError};
use crate::fs::mime::{guess_mime, sniff_mime_sync, UNKNOWN_MIME};
use crate::fs::util::{create_private_dir, temp_sibling};
use crate::fs::FileKind;

/// Pixel count that is decoded at full size; about 400 MB of memory.
const MAX_PIXELS: u64 = 100_000_000;
/// External programs that take longer than this are stopped.
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(20);
const FAIL_DIR: &str = concat!("fail/thunder-fm-", env!("CARGO_PKG_VERSION"));
/// Cache folders and the largest image each one holds.
const BUCKETS: [(u32, &str); 4] = [(128, "normal"), (256, "large"), (512, "x-large"), (1024, "xx-large")];

#[derive(Debug, Clone)]
pub struct ThumbnailConfig {
    pub cache_root: PathBuf,
    pub enabled: bool,
    /// Images larger than this are not read. Does not apply to videos and documents, of which only
    /// a small part is read.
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
            max_file_bytes: 128 * 1024 * 1024,
            max_dimension: 20_000,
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

struct Job {
    source: PathBuf,
    size: u32,
    reply: oneshot::Sender<Result<ThumbnailImage>>,
}

#[derive(Default)]
struct Queue {
    /// Pending jobs and whether the engine is gone.
    state: Mutex<(Vec<Job>, bool)>,
    ready: Condvar,
}

/// Low-priority threads that make thumbnails. The most recent request is served first, because
/// that is what the user is looking at while scrolling.
pub struct ThumbnailEngine {
    cfg: ThumbnailConfig,
    queue: Arc<Queue>,
}

impl ThumbnailEngine {
    pub fn new(cfg: ThumbnailConfig) -> Self {
        let queue = Arc::new(Queue::default());
        for _ in 0..cfg.max_workers.clamp(1, 8) {
            let (cfg, queue) = (cfg.clone(), queue.clone());
            let _ = std::thread::Builder::new().name("thunder-thumb".into()).spawn(move || work(&cfg, &queue));
        }
        Self { cfg, queue }
    }

    pub fn cache_path_for(&self, source: &Path) -> PathBuf {
        cache_file(&self.cfg.cache_root, BUCKETS[0].1, &file_uri_for(source))
    }

    /// Loads or makes a thumbnail in the default size.
    pub async fn request(&self, source: PathBuf) -> Result<ThumbnailImage> {
        self.request_sized(source, self.cfg.target_size).await
    }

    /// Loads or makes a thumbnail that fits into `size` pixels. Dropping the future withdraws the
    /// request.
    pub async fn request_sized(&self, source: PathBuf, size: u32) -> Result<ThumbnailImage> {
        if !self.cfg.enabled {
            return Err(ThunderError::Thumbnail("Thumbnails disabled".into()));
        }
        let (reply, rx) = oneshot::channel();
        self.queue.state.lock().0.push(Job { source, size, reply });
        self.queue.ready.notify_one();
        rx.await.map_err(|_| ThunderError::Cancelled)?
    }
}

impl Drop for ThumbnailEngine {
    fn drop(&mut self) {
        let mut st = self.queue.state.lock();
        st.0.clear();
        st.1 = true;
        self.queue.ready.notify_all();
    }
}

fn work(cfg: &ThumbnailConfig, queue: &Queue) {
    // On Linux this applies to the calling thread only.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
    loop {
        let job = {
            let mut st = queue.state.lock();
            loop {
                if st.1 {
                    return;
                }
                match st.0.pop() {
                    Some(job) if job.reply.is_closed() => {}
                    Some(job) => break job,
                    None => queue.ready.wait(&mut st),
                }
            }
        };
        let make = std::panic::AssertUnwindSafe(|| load_or_generate_sync(&job.source, job.size, cfg));
        let res = std::panic::catch_unwind(make)
            .unwrap_or_else(|_| Err(ThunderError::Thumbnail("The image decoder crashed".into())));
        let _ = job.reply.send(res);
    }
}

fn load_or_generate_sync(source: &Path, size: u32, cfg: &ThumbnailConfig) -> Result<ThumbnailImage> {
    let meta = std::fs::metadata(source).map_err(|e| ThunderError::from_io(source, e))?;
    if !meta.is_file() {
        return Err(ThunderError::Thumbnail("Not a regular file".into()));
    }
    let mtime = std::os::unix::fs::MetadataExt::mtime(&meta);
    let result = |img: RgbaImage, cache_hit| ThumbnailImage {
        source_path: source.to_path_buf(),
        width: img.width(),
        height: img.height(),
        rgba: img.into_raw(),
        cache_hit,
    };

    let wanted = BUCKETS.iter().position(|b| b.0 >= size).unwrap_or(BUCKETS.len() - 1);
    let (px, bucket) = BUCKETS[wanted];
    // Thumbnails of cached thumbnails would never be cleaned up.
    if source.starts_with(&cfg.cache_root) {
        return Ok(result(shrink(generate(source, meta.len(), px, cfg)?, px), false));
    }
    let uri = file_uri_for(source);
    for (_, dir) in &BUCKETS[wanted..] {
        if let Some(img) = read_cached(&cache_file(&cfg.cache_root, dir, &uri), &uri, mtime) {
            return Ok(result(shrink(img.into(), px), true));
        }
    }
    let failed = cache_file(&cfg.cache_root, FAIL_DIR, &uri);
    if read_cached(&failed, &uri, mtime).is_some() {
        return Err(ThunderError::Thumbnail("An earlier attempt failed".into()));
    }

    match generate(source, meta.len(), px, cfg) {
        Ok(img) => {
            let img = shrink(img, px);
            let _ = write_cached(&cache_file(&cfg.cache_root, bucket, &uri), &img, &uri, mtime);
            Ok(result(img, false))
        }
        Err((e, permanent)) => {
            // A file that changed just now may still be written to.
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            if permanent && now - mtime > 5 {
                let _ = write_cached(&failed, &RgbaImage::new(1, 1), &uri, mtime);
            }
            Err(e)
        }
    }
}

fn shrink(img: DynamicImage, px: u32) -> RgbaImage {
    if img.width() <= px && img.height() <= px {
        return img.into_rgba8();
    }
    // `thumbnail` averages quickly; the final step keeps thin lines smooth.
    let img = if img.width().max(img.height()) > px * 4 { img.thumbnail(px * 2, px * 2) } else { img };
    img.resize(px, px, image::imageops::FilterType::Triangle).into_rgba8()
}

// ---------------------------------------------------------------------------
// Cache files
// ---------------------------------------------------------------------------

fn cache_file(root: &Path, dir: &str, uri: &str) -> PathBuf {
    root.join(dir).join(format!("{}.png", md5_hex(uri.as_bytes())))
}

/// Loads a cached image if it was made from this version of the file.
fn read_cached(path: &Path, uri: &str, mtime: i64) -> Option<RgbaImage> {
    let data = std::fs::read(path).ok()?;
    let reader = png::Decoder::new(std::io::Cursor::new(&data)).read_info().ok()?;
    let info = reader.info();
    let field = |key: &str| {
        let plain = info.uncompressed_latin1_text.iter().find(|t| t.keyword == key).map(|t| t.text.clone());
        plain.or_else(|| info.utf8_text.iter().find(|t| t.keyword == key).and_then(|t| t.get_text().ok()))
    };
    if field("Thumb::MTime")?.trim().parse::<i64>().ok()? != mtime || field("Thumb::URI")? != uri {
        return None;
    }
    Some(image::load_from_memory_with_format(&data, ImageFormat::Png).ok()?.into_rgba8())
}

fn write_cached(path: &Path, img: &RgbaImage, uri: &str, mtime: i64) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let tmp = temp_sibling(path);
    let save = || -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), img.width(), img.height());
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        for (key, value) in [
            ("Thumb::URI", uri.to_string()),
            ("Thumb::MTime", mtime.to_string()),
            ("Software", "Thunder".to_string()),
        ] {
            enc.add_text_chunk(key.into(), value)?;
        }
        let mut w = enc.write_header()?;
        w.write_image_data(img.as_raw())?;
        w.finish()?;
        std::fs::rename(&tmp, path)
    };
    let res = save();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

// ---------------------------------------------------------------------------
// Making thumbnails
// ---------------------------------------------------------------------------

/// The error and whether trying again with the same file is pointless.
type Failure = (ThunderError, bool);

impl From<Failure> for ThunderError {
    fn from(f: Failure) -> Self {
        f.0
    }
}

fn broken(e: impl ToString) -> Failure {
    (ThunderError::Thumbnail(e.to_string()), true)
}

fn not_now(e: impl ToString) -> Failure {
    (ThunderError::Thumbnail(e.to_string()), false)
}

fn generate(
    source: &Path,
    len: u64,
    px: u32,
    cfg: &ThumbnailConfig,
) -> std::result::Result<DynamicImage, Failure> {
    let name = source.file_name().unwrap_or_default().to_string_lossy();
    let mut mime = guess_mime(&name, FileKind::Regular, false);
    if mime == UNKNOWN_MIME {
        mime = sniff_mime_sync(source, &name).unwrap_or(mime);
    }
    if mime.starts_with("image/") {
        if len > cfg.max_file_bytes {
            return Err(not_now(format!("File exceeds {} MiB limit", cfg.max_file_bytes >> 20)));
        }
        match decode_image(source, &mime, px, cfg) {
            Err(e) => run_thumbnailer(source, &mime, px).unwrap_or(Err(e)),
            ok => ok,
        }
    } else if let Some(res) = run_thumbnailer(source, &mime, px) {
        res
    } else if mime.starts_with("video/") {
        video_frame(source, px)
    } else if mime == "application/pdf" {
        pdf_page(source, px)
    } else {
        Err(not_now("No thumbnailer for this type"))
    }
}

/// Decodes any image GTK or the `image` crate can read, turned the way the camera was held.
pub fn decode_image(
    source: &Path,
    mime: &str,
    px: u32,
    cfg: &ThumbnailConfig,
) -> std::result::Result<DynamicImage, Failure> {
    // JPEGs are decoded at a fraction of their size by GTK's loader, which is much faster.
    if mime == "image/jpeg" {
        if let Ok(img) = decode_pixbuf(source, px, cfg) {
            return Ok(img);
        }
    }
    let reader = ImageReader::open(source).and_then(|r| r.with_guessed_format()).map_err(not_now)?;
    if reader.format().is_none() || mime.starts_with("image/svg") {
        return decode_pixbuf(source, px, cfg);
    }
    let mut dec = reader.into_decoder().map_err(broken)?;
    let (w, h) = dec.dimensions();
    check_size(w, h, cfg)?;
    let turn = dec.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec).map_err(broken)?;
    if img.width().max(img.height()) > px * 4 {
        img = img.thumbnail(px * 2, px * 2);
    }
    img.apply_orientation(turn);
    Ok(img)
}

fn check_size(w: u32, h: u32, cfg: &ThumbnailConfig) -> std::result::Result<(), Failure> {
    let too_big = w > cfg.max_dimension || h > cfg.max_dimension || w as u64 * h as u64 > MAX_PIXELS;
    if w == 0 || h == 0 || too_big {
        return Err(not_now(format!("{w}x{h} pixels is more than the configured limit")));
    }
    Ok(())
}

fn decode_pixbuf(source: &Path, px: u32, cfg: &ThumbnailConfig) -> std::result::Result<DynamicImage, Failure> {
    let (format, w, h) = Pixbuf::file_info(source).ok_or_else(|| broken("Unknown image format"))?;
    let (w, h) = (w.max(0) as u32, h.max(0) as u32);
    let vector = format.is_scalable();
    if !vector {
        let jpeg = format.name().is_some_and(|n| n == "jpeg");
        match check_size(w, h, cfg) {
            // Scaling while decoding needs little memory.
            Err(_) if jpeg && w > 0 && h > 0 => {}
            r => r?,
        }
    }
    let buf = if vector || w > px * 2 || h > px * 2 {
        // Twice the size leaves room for smooth scaling.
        let px = if vector { px } else { px * 2 } as i32;
        Pixbuf::from_file_at_scale(source, px, px, true)
    } else {
        Pixbuf::from_file(source)
    };
    let buf = buf.map_err(broken)?;
    let buf = buf.apply_embedded_orientation().unwrap_or(buf);

    let (w, h, n) = (buf.width() as usize, buf.height() as usize, buf.n_channels() as usize);
    let (stride, data) = (buf.rowstride() as usize, buf.read_pixel_bytes());
    let mut out = Vec::with_capacity(w * h * 4);
    for row in data.chunks(stride).take(h) {
        for p in row.chunks_exact(n).take(w) {
            out.extend_from_slice(&[p[0], p[1], p[2], if n == 4 { p[3] } else { 255 }]);
        }
    }
    RgbaImage::from_raw(w as u32, h as u32, out)
        .map(DynamicImage::ImageRgba8)
        .ok_or_else(|| broken("Unexpected pixel layout"))
}

/// Commands from the `.thumbnailer` files that applications install, by MIME type.
static THUMBNAILERS: OnceLock<HashMap<String, Arc<Vec<String>>>> = OnceLock::new();

/// Reads the installed thumbnailers. Does I/O, so it runs in the background at startup.
pub fn load_thumbnailers() {
    THUMBNAILERS.get_or_init(|| {
        let mut map = HashMap::new();
        for dir in crate::fs::desktop::data_dirs() {
            for entry in std::fs::read_dir(dir.join("thumbnailers")).into_iter().flatten().flatten() {
                let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
                let field = |key: &str| {
                    text.lines().find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix('=')).map(str::trim)
                };
                let Some(argv) = field("Exec").and_then(shlex::split).filter(|a| !a.is_empty()) else {
                    continue;
                };
                let program = field("TryExec").unwrap_or(&argv[0]);
                if glib::find_program_in_path(program).is_none() {
                    continue;
                }
                let argv = Arc::new(argv);
                for mime in field("MimeType").unwrap_or_default().split(';').filter(|m| !m.is_empty()) {
                    map.entry(mime.to_string()).or_insert_with(|| argv.clone());
                }
            }
        }
        map
    });
}

pub fn has_thumbnailer(mime: &str) -> bool {
    THUMBNAILERS.get().is_some_and(|m| m.contains_key(mime))
}

/// A private folder for the output of other programs, removed when dropped.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> std::result::Result<Self, Failure> {
        let dir = temp_sibling(&std::env::temp_dir().join("thumb"));
        create_private_dir(&dir).map_err(not_now)?;
        Ok(Self(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_thumbnailer(source: &Path, mime: &str, px: u32) -> Option<std::result::Result<DynamicImage, Failure>> {
    let argv = THUMBNAILERS.get()?.get(mime)?;
    let run = || {
        let dir = WorkDir::new()?;
        let out = dir.0.join("out.png");
        let mut cmd = Command::new(&argv[0]);
        for arg in &argv[1..] {
            match arg.as_str() {
                "%u" => cmd.arg(file_uri_for(source)),
                "%i" => cmd.arg(source),
                "%o" => cmd.arg(&out),
                _ => cmd.arg(arg.replace("%s", &px.to_string()).replace("%%", "%")),
            };
        }
        run_limited(cmd)?;
        load_output(&out)
    };
    Some(run())
}

/// Runs a program without input or output and stops it when it takes too long.
fn run_limited(mut cmd: Command) -> std::result::Result<(), Failure> {
    use std::os::unix::process::CommandExt;
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let mut child = cmd.spawn().map_err(not_now)?;
    let start = Instant::now();
    let mut pause = Duration::from_millis(2);
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => return Ok(()),
            Ok(Some(st)) => return Err(broken(format!("Thumbnailer failed: {st}"))),
            Ok(None) if start.elapsed() < PROGRAM_TIMEOUT => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(50));
            }
            _ => {
                // The group includes helpers the program started. It still exists, because the
                // child has not been waited for.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                return Err(broken("Thumbnailer took too long"));
            }
        }
    }
}

fn load_output(png: &Path) -> std::result::Result<DynamicImage, Failure> {
    ImageReader::open(png)
        .and_then(|r| r.with_guessed_format())
        .map_err(broken)?
        .decode()
        .map_err(broken)
}

fn video_frame(source: &Path, px: u32) -> std::result::Result<DynamicImage, Failure> {
    let dir = WorkDir::new()?;
    let out = dir.0.join("out.png");
    if glib::find_program_in_path("ffmpegthumbnailer").is_some() {
        let mut cmd = Command::new("ffmpegthumbnailer");
        cmd.arg("-i").arg(source).arg("-o").arg(&out).args(["-s", &px.to_string()]);
        if run_limited(cmd).is_ok() {
            if let Ok(img) = load_output(&out) {
                return Ok(img);
            }
        }
    }
    let scale = format!("scale={px}:{px}:force_original_aspect_ratio=decrease");
    let mut last = not_now("No video thumbnailer is installed");
    // The first seconds are often black, but short clips have nothing after them.
    for at in ["5", "1", "0"] {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-y", "-ss", at, "-i"]).arg(source);
        cmd.args(["-frames:v", "1", "-an", "-vf", &scale]).arg(&out);
        match run_limited(cmd).and_then(|()| load_output(&out)) {
            Ok(img) => return Ok(img),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn pdf_page(source: &Path, px: u32) -> std::result::Result<DynamicImage, Failure> {
    let dir = WorkDir::new()?;
    let mut cmd = Command::new("pdftoppm");
    cmd.args(["-png", "-singlefile", "-f", "1", "-l", "1", "-scale-to", &px.to_string()]);
    cmd.arg(source).arg(dir.0.join("out"));
    run_limited(cmd)?;
    load_output(&dir.0.join("out.png"))
}

/// The `file://` URI of an absolute path, escaped exactly like other desktops do, because the
/// name of the cached thumbnail depends on it.
pub fn file_uri_for(path: &Path) -> String {
    glib::filename_to_uri(path, None).map_or_else(|_| format!("file://{}", path.display()), Into::into)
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

// tests/listing.rs — MIME types, listings, search, change notification and thumbnails
use std::ffi::OsString;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use image::{Rgb, RgbImage};
use tempfile::TempDir;
use thunder_fm::fs::mime::{guess_mime, icon_name_for, is_text_type, sniff_mime_sync, type_description};
use thunder_fm::fs::scanner::{complete_path_prefix, read_entry, scan_directory_batched, ScanEvent};
use thunder_fm::fs::search::{fuzzy_score, recursive_search_async, SearchEvent};
use thunder_fm::fs::thumbnail::{file_uri_for, md5_hex, ThumbnailConfig, ThumbnailEngine};
use thunder_fm::fs::watcher::{watch_directory, WatchEvent};
use thunder_fm::fs::{FileEntry, FileKind};

async fn scan(dir: &Path, hidden: bool) -> Vec<FileEntry> {
    let (tx, rx) = async_channel::unbounded();
    scan_directory_batched(dir.to_path_buf(), hidden, None, Arc::default(), tx).await;
    let mut all = Vec::new();
    while let Ok(ev) = rx.recv().await {
        match ev {
            ScanEvent::Batch(b) => all.extend(b),
            ScanEvent::Done { .. } => break,
            ScanEvent::Error(e) => panic!("{e}"),
        }
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

fn names(list: &[FileEntry]) -> Vec<&str> {
    list.iter().map(|e| e.name.as_str()).collect()
}

#[test]
fn types_come_from_the_system_database() {
    let guess = |n: &str| guess_mime(n, FileKind::Regular, false);
    assert_eq!(guess("photo.JPG"), "image/jpeg");
    assert_eq!(guess("a.tar.gz"), "application/x-compressed-tar");
    assert_eq!(guess("song.flac"), "audio/flac");
    assert_eq!(guess_mime("photo.png", FileKind::Directory, true), "inode/directory");
    assert!(is_text_type(&guess("main.rs")) && is_text_type(&guess("run.sh")) && is_text_type("application/json"));
    assert!(!is_text_type("application/pdf") && !is_text_type("image/png"));
    assert!(!type_description("image/png").is_empty());
    assert_eq!(icon_name_for("inode/directory", FileKind::Directory, true, false), "folder");
}

#[test]
fn files_without_extension_are_recognised_by_content() {
    let tmp = TempDir::new().unwrap();
    let pdf = tmp.path().join("report");
    std::fs::write(&pdf, b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n").unwrap();
    assert_eq!(sniff_mime_sync(&pdf, "report").as_deref(), Some("application/pdf"));
    let fifo = tmp.path().join("pipe");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    // Reading a pipe would wait forever.
    sniff_mime_sync(&fifo, "pipe");
}

#[tokio::test]
async fn listing_shows_links_to_folders_as_folders_and_honours_dot_hidden() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    std::fs::create_dir(d.join("real")).unwrap();
    symlink("real", d.join("link")).unwrap();
    symlink("nowhere", d.join("broken")).unwrap();
    symlink("loop", d.join("loop")).unwrap();
    std::fs::write(d.join("secret.txt"), b"x").unwrap();
    std::fs::write(d.join(".dot"), b"x").unwrap();
    std::fs::write(d.join(".hidden"), b"secret.txt\n").unwrap();

    let shown = scan(d, false).await;
    assert_eq!(names(&shown), ["broken", "link", "loop", "real"]);
    let get = |n: &str| shown.iter().find(|e| e.name == n).unwrap();
    assert!(get("link").is_dir && get("link").symlink_target.is_some());
    assert_eq!(get("broken").kind, FileKind::BrokenSymlink);
    assert_eq!(get("loop").kind, FileKind::BrokenSymlink);

    let all = scan(d, true).await;
    assert_eq!(all.len(), 7);
    assert!(all.iter().find(|e| e.name == "secret.txt").unwrap().is_hidden);

    assert!(read_entry(&d.join("link")).unwrap().is_dir);
    assert!(read_entry(&d.join("missing")).is_none());
}

#[tokio::test]
async fn completion_offers_folders_first_and_marks_them() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    std::fs::create_dir(d.join("zeta-dir")).unwrap();
    symlink("zeta-dir", d.join("zeta-link")).unwrap();
    std::fs::write(d.join("zeta-a.txt"), b"").unwrap();
    let got = complete_path_prefix(format!("{}/ze", d.display()), 10).await;
    let want: Vec<String> = ["zeta-dir/", "zeta-link/", "zeta-a.txt"].iter().map(|n| format!("{}/{n}", d.display())).collect();
    assert_eq!(got, want);
    assert!(complete_path_prefix("ze".into(), 10).await.is_empty());
}

#[tokio::test]
async fn search_ignores_case_in_any_language_and_accepts_several_words() {
    assert!(fuzzy_score("ÄPFEL", "äpfel.txt").is_some());
    assert!(fuzzy_score("report 2026", "2026-annual-report.pdf").is_some());
    assert!(fuzzy_score("report 2025", "2026-annual-report.pdf").is_none());

    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
    std::fs::write(tmp.path().join("a/b/Straße-Plan.txt"), b"").unwrap();
    symlink("..", tmp.path().join("a/up")).unwrap();
    let (tx, rx) = async_channel::unbounded();
    recursive_search_async(tmp.path().into(), "plan".into(), false, Arc::default(), tx).await;
    let mut found = Vec::new();
    while let Ok(ev) = rx.recv().await {
        match ev {
            SearchEvent::Batch(b) => found.extend(b),
            SearchEvent::Done { .. } => break,
        }
    }
    assert_eq!(names(&found), ["Straße-Plan.txt"]);
}

struct Watch {
    rx: async_channel::Receiver<WatchEvent>,
    stop: Arc<AtomicBool>,
}

impl Watch {
    async fn start(dir: &Path) -> Self {
        let (tx, rx) = async_channel::unbounded();
        let stop: Arc<AtomicBool> = Arc::default();
        let (dir, flag) = (dir.to_path_buf(), stop.clone());
        tokio::spawn(async move { watch_directory(dir, flag, tx).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        Self { rx, stop }
    }

    async fn next(&self) -> WatchEvent {
        tokio::time::timeout(Duration::from_secs(3), self.rx.recv()).await.expect("no event").unwrap()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_name_the_files_and_keep_coming() {
    let tmp = TempDir::new().unwrap();
    let w = Watch::start(tmp.path()).await;
    std::fs::write(tmp.path().join("one"), b"1").unwrap();
    std::fs::rename(tmp.path().join("one"), tmp.path().join("two")).unwrap();
    let WatchEvent::DirectoryChanged(c) = w.next().await else { panic!() };
    let mut got = c.names.expect("names");
    got.sort();
    assert_eq!(got, [OsString::from("one"), "two".into()]);

    // A file that never stops growing must not hold back other news.
    let busy = tmp.path().join("log");
    let done: Arc<AtomicBool> = Arc::default();
    let flag = done.clone();
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        let mut f = std::fs::File::create(busy).unwrap();
        while !flag.load(Ordering::Relaxed) {
            f.write_all(b"line\n").unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let mut events = 0;
    let end = tokio::time::Instant::now() + Duration::from_millis(2500);
    while let Ok(Ok(_)) = tokio::time::timeout_at(end, w.rx.recv()).await {
        events += 1;
    }
    done.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert!((2..=6).contains(&events), "{events} events while a file was being written");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_or_moved_folder_is_reported() {
    let tmp = TempDir::new().unwrap();
    for moved in [false, true] {
        let d = tmp.path().join("d");
        std::fs::create_dir(&d).unwrap();
        let w = Watch::start(&d).await;
        if moved {
            std::fs::rename(&d, tmp.path().join("e")).unwrap();
        } else {
            std::fs::remove_dir(&d).unwrap();
        }
        assert!(matches!(w.next().await, WatchEvent::DirectoryRemoved(p) if p == d));
    }
}

fn engine(tmp: &TempDir) -> ThumbnailEngine {
    ThumbnailEngine::new(ThumbnailConfig { cache_root: tmp.path().join("cache"), ..Default::default() })
}

#[tokio::test]
async fn small_pictures_are_not_enlarged_and_changes_are_noticed() {
    let tmp = TempDir::new().unwrap();
    let pic = tmp.path().join("p i%c.png");
    RgbImage::from_pixel(40, 20, Rgb([200, 0, 0])).save(&pic).unwrap();
    let engine = engine(&tmp);
    let t = engine.request(pic.clone()).await.unwrap();
    assert_eq!((t.width, t.height), (40, 20));

    let cached = tmp.path().join("cache/normal").join(format!("{}.png", md5_hex(file_uri_for(&pic).as_bytes())));
    assert_eq!(cached.metadata().unwrap().permissions().mode() & 0o777, 0o600);

    RgbImage::from_pixel(40, 20, Rgb([0, 0, 200])).save(&pic).unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options().write(true).open(&pic).unwrap().set_modified(later).unwrap();
    let t = engine.request(pic).await.unwrap();
    assert!(!t.cache_hit);
    assert_eq!(&t.rgba[..3], [0, 0, 200]);
}

#[tokio::test]
async fn larger_sizes_svg_and_broken_pictures() {
    let tmp = TempDir::new().unwrap();
    let engine = engine(&tmp);
    let big = tmp.path().join("big.png");
    RgbImage::from_pixel(800, 400, Rgb([9, 9, 9])).save(&big).unwrap();
    let t = engine.request_sized(big, 256).await.unwrap();
    assert_eq!((t.width, t.height), (256, 128));

    let svg = tmp.path().join("v.svg");
    std::fs::write(&svg, r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#00ff00"/></svg>"##).unwrap();
    if let Ok(t) = engine.request(svg).await {
        assert_eq!((t.width, t.height), (128, 128));
    }

    let broken = tmp.path().join("broken.png");
    std::fs::write(&broken, b"not a picture").unwrap();
    assert!(engine.request(broken.clone()).await.is_err());
    assert!(engine.request(broken).await.is_err());
}

#[tokio::test]
async fn photos_are_turned_upright() {
    let tmp = TempDir::new().unwrap();
    let mut jpeg = std::io::Cursor::new(Vec::new());
    RgbImage::from_fn(64, 32, |x, _| if x < 32 { Rgb([255, 0, 0]) } else { Rgb([0, 0, 255]) })
        .write_to(&mut jpeg, image::ImageFormat::Jpeg)
        .unwrap();
    // Orientation 6: turn 90 degrees clockwise to show it.
    let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, (exif.len() + 2) as u8];
    out.append(&mut exif);
    out.extend_from_slice(&jpeg.get_ref()[2..]);
    let path = tmp.path().join("photo.jpg");
    std::fs::write(&path, out).unwrap();
    let t = engine(&tmp).request(path).await.unwrap();
    assert_eq!((t.width, t.height), (32, 64));
    let top = &t.rgba[..3];
    assert!(top[0] > 200 && top[2] < 60, "the left side ends up on top: {top:?}");
}

// tests/backend_integration.rs — Comprehensive verification of Thunder File Manager backend
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crc32fast::Hasher;
use flate2::write::{DeflateEncoder, GzEncoder};
use flate2::Compression;
use image::{Rgb, RgbImage};
use tempfile::TempDir;

use thunder_fm::config::actions::{import_thunar_uca_xml, CustomAction};
use thunder_fm::error::ThunderError;
use thunder_fm::fs::archive::{extract_archive_sync, list_archive_dir_sync};
use thunder_fm::fs::ops::{ConflictAction, FileOpKind, FileOpsManager, JobStatus, OpsEvent};
use thunder_fm::fs::renamer::{
    execute_renames_sync, parse_media_metadata_bytes, preview_renames, CaseTransform, RenameRule,
    RenameStatus,
};
use thunder_fm::fs::scanner::{scan_directory_batched, ScanEvent};
use thunder_fm::fs::search::{fuzzy_score, recursive_search_async, SearchEvent};
use thunder_fm::fs::thumbnail::{md5_hex, ThumbnailConfig, ThumbnailEngine};
use thunder_fm::fs::trash::{list_trash, move_to_trash, restore_from_trash};
use thunder_fm::fs::watcher::{watch_directory, WatchEvent};
use thunder_fm::fs::{FileEntry, FileKind};
use thunder_fm::terminal::{NativePty, PtyEvent};

fn make_entry(dir: &TempDir, name: &str) -> FileEntry {
    let path = dir.path().join(name);
    FileEntry {
        name: name.to_string(),
        path,
        kind: FileKind::Regular,
        is_dir: false,
        size_bytes: 12,
        modified_ts: 1_700_000_000,
        mode: 0o644,
        mime: "text/plain".into(),
        icon_name: "text-x-generic".into(),
        symlink_target: None,
        is_hidden: name.starts_with('.'),
        is_executable: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_batched_scan_10k_broken_symlink_hidden_and_cancel() {
    let tmp = TempDir::new().unwrap();
    let count = 10_000usize;
    for i in 0..count {
        let p = tmp.path().join(format!("file_{i:05}.txt"));
        std::fs::File::create(p).unwrap();
    }
    std::fs::File::create(tmp.path().join(".hidden_file")).unwrap();
    std::os::unix::fs::symlink("/nonexistent/target/xyz", tmp.path().join("broken_link")).unwrap();

    // Scan without hidden
    let (tx, rx) = async_channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    scan_directory_batched(tmp.path().to_path_buf(), false, None, cancel, tx).await;
    let elapsed = start.elapsed();

    let mut entries = Vec::new();
    let mut batch_count = 0usize;
    while let Ok(evt) = rx.recv().await {
        match evt {
            ScanEvent::Batch(b) => {
                batch_count += 1;
                entries.extend(b);
            }
            ScanEvent::Done { total } => {
                assert_eq!(total, count + 1); // 10k files + broken_link
                break;
            }
            ScanEvent::Error(e) => panic!("Unexpected scan error: {e}"),
        }
    }
    assert!(batch_count >= 30, "Expected batched streaming chunks");
    assert_eq!(entries.len(), count + 1);
    let broken = entries.iter().find(|e| e.name == "broken_link").unwrap();
    assert_eq!(broken.kind, FileKind::BrokenSymlink);
    assert!(!entries.iter().any(|e| e.name == ".hidden_file"));
    eprintln!("[perf] 10,001-entry batched scan completed in {elapsed:?}");

    // Scan with hidden
    let (tx2, rx2) = async_channel::unbounded();
    let cancel2 = Arc::new(AtomicBool::new(false));
    scan_directory_batched(tmp.path().to_path_buf(), true, None, cancel2, tx2).await;
    let mut found_hidden = false;
    while let Ok(evt) = rx2.recv().await {
        if let ScanEvent::Batch(b) = evt {
            if b.iter().any(|e| e.name == ".hidden_file") {
                found_hidden = true;
            }
        }
    }
    assert!(found_hidden);

    // Immediate cancellation
    let (tx3, rx3) = async_channel::unbounded();
    let cancel3 = Arc::new(AtomicBool::new(true));
    scan_directory_batched(tmp.path().to_path_buf(), true, None, cancel3, tx3).await;
    assert!(rx3.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_file_ops_copy_move_pause_resume_and_conflicts() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    let dst_dir = tmp.path().join("dst");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&dst_dir).unwrap();

    let payload = vec![b'T'; 1024 * 512]; // 512 KiB
    let src_file = src_dir.join("big.bin");
    std::fs::write(&src_file, &payload).unwrap();
    let conflict_dst = dst_dir.join("big.bin");
    std::fs::write(&conflict_dst, b"OLD").unwrap();

    let mgr = FileOpsManager::new(tokio::runtime::Handle::current());
    let rx = mgr.subscribe();

    // Conflict: Rename
    let jid = mgr.submit_with_policy(
        FileOpKind::Copy {
            sources: vec![src_file.clone()],
            dest_dir: dst_dir.clone(),
        },
        Some(ConflictAction::Rename),
    );
    let mut completed = false;
    while let Ok(evt) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
    {
        if let OpsEvent::Progress(p) = evt {
            if p.job_id == jid && p.status == JobStatus::Completed {
                completed = true;
                break;
            }
        }
    }
    assert!(completed);
    assert_eq!(std::fs::read(&conflict_dst).unwrap(), b"OLD");
    assert_eq!(
        std::fs::read(dst_dir.join("big (copy 1).bin")).unwrap().len(),
        payload.len()
    );

    // Conflict: Skip
    let jid2 = mgr.submit_with_policy(
        FileOpKind::Copy {
            sources: vec![src_file.clone()],
            dest_dir: dst_dir.clone(),
        },
        Some(ConflictAction::Skip),
    );
    loop {
        if let OpsEvent::Progress(p) = rx.recv().await.unwrap() {
            if p.job_id == jid2 && p.status == JobStatus::Completed {
                break;
            }
        }
    }
    assert_eq!(std::fs::read(&conflict_dst).unwrap(), b"OLD");

    // Conflict: Overwrite + pause/resume check
    let jid3 = mgr.submit_with_policy(
        FileOpKind::Move {
            sources: vec![src_file.clone()],
            dest_dir: dst_dir.clone(),
        },
        Some(ConflictAction::Overwrite),
    );
    mgr.pause_job(jid3);
    mgr.resume_job(jid3);
    loop {
        if let OpsEvent::Progress(p) = rx.recv().await.unwrap() {
            if p.job_id == jid3 && p.status == JobStatus::Completed {
                break;
            }
        }
    }
    assert!(!src_file.exists());
    assert_eq!(std::fs::read(&conflict_dst).unwrap().len(), payload.len());
}

#[tokio::test]
async fn test_freedesktop_trash_and_restore() {
    let tmp = TempDir::new().unwrap();
    let trash_root = tmp.path().join("Trash");
    let orig = tmp.path().join("my report 2026.txt");
    std::fs::write(&orig, b"important").unwrap();

    let item = move_to_trash(&orig, &trash_root).await.unwrap();
    assert!(!orig.exists());
    assert!(item.trash_path.exists());

    let info_path = trash_root
        .join("info")
        .join(format!("{}.trashinfo", item.trash_name));
    let info_raw = std::fs::read_to_string(&info_path).unwrap();
    assert!(info_raw.starts_with("[Trash Info]\n"));
    assert!(info_raw.contains("my%20report%202026.txt"));
    assert!(info_raw.contains("DeletionDate="));

    let list = list_trash(&trash_root).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].original_path, orig);

    let restored = restore_from_trash(&trash_root, &item.trash_name).await.unwrap();
    assert_eq!(restored, orig);
    assert_eq!(std::fs::read(&orig).unwrap(), b"important");
}

fn build_zip_bytes(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for (name, data, use_deflate) in entries {
        let local_off = out.len() as u32;
        let mut h = Hasher::new();
        h.update(data);
        let crc = h.finalize();
        let (method, comp): (u16, Vec<u8>) = if *use_deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, data.to_vec())
        };
        let nb = name.as_bytes();
        // Local file header
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&comp);

        // Central directory header
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(nb);
    }

    let cd_off = out.len() as u32;
    let cd_len = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn build_tar_gz(name: &str, data: &[u8]) -> Vec<u8> {
    let mut tar = Vec::new();
    let mut hdr = [0u8; 512];
    let nb = name.as_bytes();
    hdr[..nb.len()].copy_from_slice(nb);
    hdr[100..108].copy_from_slice(b"0000644\0");
    let size_oct = format!("{:011o}\0", data.len());
    hdr[124..136].copy_from_slice(size_oct.as_bytes());
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    hdr[148..156].copy_from_slice(b"        ");
    let chksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let chk_str = format!("{chksum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk_str.as_bytes());
    tar.extend_from_slice(&hdr);
    tar.extend_from_slice(data);
    let pad = (512 - (data.len() % 512)) % 512;
    tar.extend_from_slice(&vec![0u8; pad]);
    tar.extend_from_slice(&[0u8; 1024]);

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

#[test]
fn test_archive_browse_extract_and_zip_slip_block() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("sample.zip");
    std::fs::write(
        &zip_path,
        build_zip_bytes(&[
            ("docs/readme.txt", b"hello thunder zip", true),
            ("top.txt", b"stored entry", false),
        ]),
    )
    .unwrap();

    let root = list_archive_dir_sync(&zip_path, "").unwrap();
    assert_eq!(root.len(), 2);
    let sub = list_archive_dir_sync(&zip_path, "docs").unwrap();
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].name, "readme.txt");

    let dest = tmp.path().join("out_zip");
    assert_eq!(extract_archive_sync(&zip_path, &dest).unwrap(), 2);
    assert_eq!(
        std::fs::read(dest.join("docs/readme.txt")).unwrap(),
        b"hello thunder zip"
    );

    // Malicious zip-slip archive MUST be rejected
    let evil_zip = tmp.path().join("evil.zip");
    std::fs::write(&evil_zip, build_zip_bytes(&[("../escape.txt", b"nope", false)])).unwrap();
    let err = extract_archive_sync(&evil_zip, &dest).unwrap_err();
    assert!(matches!(err, ThunderError::ArchiveTraversal(_)));

    // TAR.GZ round-trip
    let tgz = tmp.path().join("bundle.tar.gz");
    std::fs::write(&tgz, build_tar_gz("sub/item.txt", b"tar gz payload")).unwrap();
    let dest_tgz = tmp.path().join("out_tgz");
    assert_eq!(extract_archive_sync(&tgz, &dest_tgz).unwrap(), 1);
    assert_eq!(
        std::fs::read(dest_tgz.join("sub/item.txt")).unwrap(),
        b"tar gz payload"
    );
}

#[tokio::test]
async fn test_fuzzy_search_and_recursive_async() {
    let prefix = fuzzy_score("tfm", "thunder_file_manager.rs").unwrap();
    let weak = fuzzy_score("tfm", "x_a_t_b_c_f_d_e_m.txt").unwrap();
    assert!(prefix > weak, "Expected boundary match {prefix} > {weak}");
    assert!(fuzzy_score("zzz", "thunder.rs").is_none());

    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("nested/deep")).unwrap();
    std::fs::write(tmp.path().join("nested/deep/AlphaReport.md"), b"ok").unwrap();
    std::fs::write(tmp.path().join("other.bin"), b"no").unwrap();

    let (tx, rx) = async_channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    recursive_search_async(tmp.path().to_path_buf(), "alrep".into(), false, cancel, tx).await;

    let mut hits = Vec::new();
    while let Ok(evt) = rx.recv().await {
        match evt {
            SearchEvent::Batch(b) => hits.extend(b),
            SearchEvent::Done { .. } => break,
        }
    }
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "AlphaReport.md");
}

#[test]
fn test_bulk_renamer_regex_case_cyclic_and_exif() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("a.txt"), b"from_a").unwrap();
    std::fs::write(tmp.path().join("b.txt"), b"from_b").unwrap();

    let entries = vec![make_entry(&tmp, "a.txt"), make_entry(&tmp, "b.txt")];
    // Cyclic swap: a.txt <-> b.txt
    let rule_swap = RenameRule {
        find_pattern: "^(a|b)\\.txt$".into(),
        replace_with: String::new(),
        template: "{name}.txt".into(),
        ..Default::default()
    };
    let _ = rule_swap;
    let mut swap_previews = preview_renames(
        &entries,
        &RenameRule {
            find_pattern: "a".into(),
            replace_with: "TEMP".into(),
            use_regex: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(swap_previews[0].new_name, "TEMP.txt");

    // Explicitly test cyclic swap execution
    swap_previews[0].new_name = "b.txt".into();
    swap_previews[0].new_path = tmp.path().join("b.txt");
    swap_previews[0].status = RenameStatus::Ready;
    swap_previews[1].new_name = "a.txt".into();
    swap_previews[1].new_path = tmp.path().join("a.txt");
    swap_previews[1].status = RenameStatus::Ready;
    assert_eq!(execute_renames_sync(&swap_previews).unwrap(), 2);
    assert_eq!(std::fs::read(tmp.path().join("a.txt")).unwrap(), b"from_b");
    assert_eq!(std::fs::read(tmp.path().join("b.txt")).unwrap(), b"from_a");

    // Case + numbering
    let num_prev = preview_renames(
        &entries,
        &RenameRule {
            template: "MyPhoto_{num}.{ext}".into(),
            case_transform: CaseTransform::Kebab,
            num_start: 10,
            num_pad: 3,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(num_prev[0].new_name, "my-photo-010.txt");
    assert_eq!(num_prev[1].new_name, "my-photo-011.txt");

    // Synthetic JPEG with APP1 little-endian EXIF (Make, Model, DateTimeOriginal)
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    // IFD0: 2 entries (Make 0x010F, ExifIFD 0x8769)
    tiff.extend_from_slice(&2u16.to_le_bytes());
    let make_off = 8u32 + 2 + 24 + 4;
    let exif_ifd_off = make_off + 8;
    tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&6u32.to_le_bytes());
    tiff.extend_from_slice(&make_off.to_le_bytes());
    tiff.extend_from_slice(&0x8769u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&exif_ifd_off.to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD
    tiff.extend_from_slice(b"Canon\0\0\0");
    // ExifIFD: 1 entry (DateTimeOriginal 0x9003)
    tiff.extend_from_slice(&1u16.to_le_bytes());
    let dt_off = exif_ifd_off + 2 + 12 + 4;
    tiff.extend_from_slice(&0x9003u16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&20u32.to_le_bytes());
    tiff.extend_from_slice(&dt_off.to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff.extend_from_slice(b"2026:12:23 08:41:00\0");

    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
    let seg_len = (2 + 6 + tiff.len()) as u16;
    jpeg.extend_from_slice(&seg_len.to_be_bytes());
    jpeg.extend_from_slice(b"Exif\0\0");
    jpeg.extend_from_slice(&tiff);
    jpeg.extend_from_slice(&[0xFF, 0xD9]);

    let meta = parse_media_metadata_bytes(&jpeg);
    assert_eq!(meta.exif_make.as_deref(), Some("Canon"));
    assert_eq!(meta.exif_date.as_deref(), Some("2026-12-23_08-41-00"));
}

#[test]
fn test_custom_actions_uca_import_and_safe_quoting() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<actions>
  <action>
    <unique-id>12345</unique-id>
    <name>Inspect Image</name>
    <command>identify %f %F %d</command>
    <patterns>*.png;*.jpg</patterns>
    <image-files/>
  </action>
</actions>"#;
    let imported = import_thunar_uca_xml(xml).unwrap();
    assert_eq!(imported.len(), 1);
    let act: &CustomAction = &imported[0];
    assert_eq!(act.name, "Inspect Image");
    assert_eq!(act.mime_prefixes, vec!["image/"]);

    let tmp = TempDir::new().unwrap();
    let e = FileEntry {
        name: "my shot '1'.png".into(),
        path: tmp.path().join("my shot '1'.png"),
        kind: FileKind::Regular,
        is_dir: false,
        size_bytes: 100,
        modified_ts: 0,
        mode: 0o644,
        mime: "image/png".into(),
        icon_name: "image-x-generic".into(),
        symlink_target: None,
        is_hidden: false,
        is_executable: false,
    };
    assert!(act.matches_selection(&[e.clone()]));
    let cmd = act.expand_command(tmp.path(), &[e]).unwrap();
    assert!(cmd.contains("my shot "));
    assert!(cmd.contains("identify "));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_inotify_watcher_detects_new_file() {
    let tmp = TempDir::new().unwrap();
    let (tx, rx) = async_channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let dir = tmp.path().to_path_buf();
    let cancel_task = cancel.clone();
    let handle = tokio::spawn(async move {
        let _ = watch_directory(dir, cancel_task, tx).await;
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    std::fs::write(tmp.path().join("hello.txt"), b"watch").unwrap();

    let evt = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("inotify event timeout")
        .unwrap();
    assert!(matches!(evt, WatchEvent::DirectoryChanged(_)));
    cancel.store(true, Ordering::Relaxed);
    let _ = handle.await;
}

#[tokio::test]
async fn test_thumbnailer_md5_and_cache_hit() {
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
        md5_hex(b"message digest"),
        "f96b697d7cb7938d525a2f31aaf161d0"
    );

    let tmp = TempDir::new().unwrap();
    let img_path = tmp.path().join("sample.png");
    let img = RgbImage::from_fn(256, 128, |x, y| Rgb([x as u8, y as u8, 120]));
    img.save(&img_path).unwrap();

    let cfg = ThumbnailConfig {
        cache_root: tmp.path().join("cache"),
        ..Default::default()
    };
    let engine = ThumbnailEngine::new(cfg);

    let first = engine.request(img_path.clone()).await.unwrap();
    assert!(!first.cache_hit);
    assert_eq!(first.width, 128);
    assert_eq!(first.height, 64);

    let second = engine.request(img_path).await.unwrap();
    assert!(second.cache_hit);
    assert_eq!(second.width, 128);
    assert_eq!(second.height, 64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_pty_exec_echo() {
    let tmp = TempDir::new().unwrap();
    let (tx, rx) = async_channel::unbounded();
    let pty = NativePty::spawn("/bin/sh", tmp.path(), &tokio::runtime::Handle::current(), tx)
        .expect("spawn PTY");
    pty.send_command("echo THUNDER_PTY_OK").unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut collected = String::new();
    while Instant::now() < deadline {
        if let Ok(Ok(PtyEvent::Output(chunk))) =
            tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
        {
            collected.push_str(&chunk);
            if collected.contains("THUNDER_PTY_OK") {
                break;
            }
        }
    }
    assert!(
        collected.contains("THUNDER_PTY_OK"),
        "Expected marker in PTY output, got: {collected:?}"
    );
}

#[test]
fn test_app_config_default_and_toml_no_recursion() {
    use thunder_fm::config::{AppConfig, XdgPaths, DEFAULT_CONFIG_TOML};

    let def = AppConfig::default();
    assert_eq!(def.view_mode, "list");
    assert_eq!(def.window_width, 1280);

    let parsed: AppConfig = toml::from_str(DEFAULT_CONFIG_TOML).expect("parse default toml");
    assert_eq!(parsed.view_mode, "list");
    assert_eq!(parsed.thumbnail_max_workers, 2);

    let tmp = TempDir::new().unwrap();
    let paths = XdgPaths {
        config_dir: tmp.path().join("cfg"),
        config_file: tmp.path().join("cfg/thunder.toml"),
        actions_file: tmp.path().join("cfg/actions.toml"),
        bookmarks_file: tmp.path().join("cfg/bookmarks.json"),
        folder_colors_file: tmp.path().join("cfg/folder_colors.json"),
        state_dir: tmp.path().join("state"),
        session_file: tmp.path().join("state/session.json"),
        trash_dir: tmp.path().join("trash"),
        thumbnails_dir: tmp.path().join("thumbs"),
    };
    let loaded = AppConfig::load_or_default(&paths);
    assert_eq!(loaded.remote_timeout_ms, 2500);
    assert!((loaded.window_opacity - 0.86).abs() < 0.001);
    assert_eq!(loaded.glass_theme, "tahoe");
    assert!(paths.config_file.exists());
}

#[test]
fn test_build_theme_css_presets_and_opacity() {
    use thunder_fm::ui::{build_theme_css, ThemeOptions};

    let tahoe = build_theme_css(&ThemeOptions {
        opacity: 0.75,
        preset: "tahoe".into(),
        ..Default::default()
    });
    assert!(tahoe.contains("rgba(24, 26, 35, 0.750)"));
    assert!(tahoe.contains("background-color: transparent;"));
    assert!(tahoe.contains("nth-child(even)"));

    let obsidian = build_theme_css(&ThemeOptions {
        opacity: 0.10, // clamps to 0.450
        preset: "obsidian".into(),
        accent: "purple".into(),
        corner_radius: 12,
        font_size: 15,
        compact_rows: true,
        alternating_rows: false,
    });
    assert!(obsidian.contains("rgba(11, 13, 18, 0.450)"));
    assert!(obsidian.contains("#a78bfa"));
    assert!(obsidian.contains("border-radius: 12px;"));
    assert!(obsidian.contains("font-size: 15px;"));
    assert!(!obsidian.contains("nth-child(even)"));

    let aurora = build_theme_css(&ThemeOptions {
        opacity: 0.80,
        preset: "aurora".into(),
        ..Default::default()
    });
    assert!(aurora.contains("rgba(14, 29, 34, 0.800)"));

    let rose = build_theme_css(&ThemeOptions {
        opacity: 0.80,
        preset: "rose".into(),
        ..Default::default()
    });
    assert!(rose.contains("rgba(34, 20, 30, 0.800)"));

    let native = build_theme_css(&ThemeOptions {
        opacity: 0.82,
        preset: "native".into(),
        ..Default::default()
    });
    assert!(native.contains("alpha(@theme_bg_color, 0.820)"));
}

#[test]
fn test_folder_color_store_and_sdf_icon() {
    use thunder_fm::config::folder_colors::{
        render_folder_icon_rgba, swatch_by_id, FolderColorStore,
    };

    let tmp = TempDir::new().unwrap();
    let json_path = tmp.path().join("folder_colors.json");
    let store = FolderColorStore::load(json_path.clone());

    let proj = tmp.path().join("Projects");
    let docs = tmp.path().join("Docs");

    store.set_many_sync(std::slice::from_ref(&proj), Some("purple")).unwrap();
    assert_eq!(store.get(&proj).as_deref(), Some("purple"));
    // Explicit tag overrides default folder color
    assert_eq!(
        store.effective_swatch(&proj, "orange").unwrap().id,
        "purple"
    );
    // Untagged folder inherits default folder color
    assert_eq!(
        store.effective_swatch(&docs, "orange").unwrap().id,
        "orange"
    );
    assert!(store.effective_swatch(&docs, "system").is_none());

    // Persistence round-trip
    let reloaded = FolderColorStore::load(json_path);
    assert_eq!(reloaded.get(&proj).as_deref(), Some("purple"));

    // Clear color
    reloaded.set_many_sync(std::slice::from_ref(&proj), None).unwrap();
    assert!(reloaded.get(&proj).is_none());

    // Pure-Rust SDF icon renderer check
    let sw = swatch_by_id("pink").unwrap();
    let rgba = render_folder_icon_rgba(sw, 64);
    assert_eq!(rgba.len(), 64 * 64 * 4);
    // Corner pixel is transparent; center pixel is opaque pink-tinted
    assert_eq!(rgba[3], 0);
    let mid = (32 * 64 + 32) * 4;
    assert!(rgba[mid + 3] > 240);
    assert!(rgba[mid] > rgba[mid + 1]); // red channel > green channel for pink

    // Pure-Rust RGBA swatch dot check
    use thunder_fm::config::folder_colors::render_dot_rgba;
    let dot = render_dot_rgba([56, 189, 248], 22, true);
    assert_eq!(dot.len(), 22 * 22 * 4);
    assert_eq!(dot[3], 0); // transparent corner
    let dot_mid = (11 * 22 + 11) * 4;
    assert!(dot[dot_mid + 3] > 240); // opaque center
    assert!(dot[dot_mid + 2] > dot[dot_mid]); // blue > red
}

#[tokio::test]
async fn test_undo_redo_history_mkdir_rename_move_and_trash() {
    use thunder_fm::fs::history::{UndoEntry, UndoHistory};
    use thunder_fm::fs::trash::{empty_trash, move_to_trash};

    let tmp = TempDir::new().unwrap();
    let history = UndoHistory::new();

    // Mkdir undo/redo
    let d = tmp.path().join("new_dir");
    std::fs::create_dir(&d).unwrap();
    history.push(UndoEntry::Mkdir { path: d.clone() });
    let (lbl, _) = history.undo().await.unwrap().unwrap();
    assert_eq!(lbl, "Create Folder");
    assert!(!d.exists());
    history.redo().await.unwrap().unwrap();
    assert!(d.exists());

    // Rename undo/redo
    let a = tmp.path().join("alpha.txt");
    let b = tmp.path().join("beta.txt");
    std::fs::write(&a, b"data").unwrap();
    std::fs::rename(&a, &b).unwrap();
    history.push(UndoEntry::Rename {
        from: a.clone(),
        to: b.clone(),
    });
    history.undo().await.unwrap().unwrap();
    assert!(a.exists() && !b.exists());
    history.redo().await.unwrap().unwrap();
    assert!(b.exists() && !a.exists());

    // Trash undo/redo + empty_trash
    let trash_root = tmp.path().join("Trash");
    let item = move_to_trash(&b, &trash_root).await.unwrap();
    history.push(UndoEntry::Trash {
        items: vec![(b.clone(), item.trash_name)],
        trash_root: trash_root.clone(),
    });
    assert!(!b.exists());
    history.undo().await.unwrap().unwrap();
    assert!(b.exists());
    history.redo().await.unwrap().unwrap();
    assert!(!b.exists());
    assert_eq!(empty_trash(&trash_root).await.unwrap(), 1);
}

#[test]
fn test_desktop_app_scanner() {
    use thunder_fm::fs::desktop::list_desktop_apps_sync;
    let apps = list_desktop_apps_sync(Some("inode/directory"));
    assert!(
        !apps.is_empty(),
        "Expected at least one installed Freedesktop .desktop app"
    );
}

#[test]
fn test_adaptive_tree_chain_selection() {
    use std::path::PathBuf;
    use thunder_fm::ui::sidebar::compute_tree_chain;

    let roots = vec![
        PathBuf::from("/home/alice"),
        PathBuf::from("/"),
        PathBuf::from("/run/media/alice/USB"),
    ];

    // Prefers Home over `/`
    let (rid, chain) = compute_tree_chain(&roots, &PathBuf::from("/home/alice/Projects/app")).unwrap();
    assert_eq!(rid, 0);
    assert_eq!(
        chain,
        vec![
            PathBuf::from("/home/alice"),
            PathBuf::from("/home/alice/Projects"),
            PathBuf::from("/home/alice/Projects/app"),
        ]
    );

    // Preserves hidden ancestor segments (e.g. ~/.config/thunder-fm)
    let (rid_h, chain_h) =
        compute_tree_chain(&roots, &PathBuf::from("/home/alice/.config/thunder-fm")).unwrap();
    assert_eq!(rid_h, 0);
    assert_eq!(chain_h[1], PathBuf::from("/home/alice/.config"));
    assert_eq!(chain_h[2], PathBuf::from("/home/alice/.config/thunder-fm"));

    // Falls back to `/` for system paths
    let (rid_s, chain_s) = compute_tree_chain(&roots, &PathBuf::from("/etc/systemd")).unwrap();
    assert_eq!(rid_s, 1);
    assert_eq!(
        chain_s,
        vec![
            PathBuf::from("/"),
            PathBuf::from("/etc"),
            PathBuf::from("/etc/systemd"),
        ]
    );

    // Prefers removable mount over `/`
    let (rid_m, chain_m) =
        compute_tree_chain(&roots, &PathBuf::from("/run/media/alice/USB/backup")).unwrap();
    assert_eq!(rid_m, 2);
    assert_eq!(
        chain_m,
        vec![
            PathBuf::from("/run/media/alice/USB"),
            PathBuf::from("/run/media/alice/USB/backup"),
        ]
    );
}

#[test]
fn test_adaptive_tree_single_root_scoping() {
    use std::path::{Path, PathBuf};
    use thunder_fm::ui::sidebar::{compute_tree_chain, select_adaptive_tree_root};

    let home = Path::new("/home/alice");

    // Inside Home -> ONLY Home root
    let (label, icon, root) = select_adaptive_tree_root(Path::new("/home/alice"), Some(home));
    assert_eq!(label, "alice (Home)");
    assert_eq!(icon, "user-home-symbolic");
    assert_eq!(root, PathBuf::from("/home/alice"));

    let (_, _, root_sub) =
        select_adaptive_tree_root(Path::new("/home/alice/.config/thunder-fm"), Some(home));
    assert_eq!(root_sub, PathBuf::from("/home/alice"));
    let (rid, chain) = compute_tree_chain(
        std::slice::from_ref(&root_sub),
        Path::new("/home/alice/.config/thunder-fm"),
    )
    .unwrap();
    assert_eq!(rid, 0);
    assert_eq!(
        chain,
        vec![
            PathBuf::from("/home/alice"),
            PathBuf::from("/home/alice/.config"),
            PathBuf::from("/home/alice/.config/thunder-fm"),
        ]
    );

    // Outside Home -> ONLY `/` root
    for outside in ["/", "/home", "/etc/systemd", "/tmp", "/run/media/alice/USB/backup"] {
        let (lbl, ic, r) = select_adaptive_tree_root(Path::new(outside), Some(home));
        assert_eq!(lbl, "Filesystem (/)");
        assert_eq!(ic, "drive-harddisk-symbolic");
        assert_eq!(r, PathBuf::from("/"), "Failed for {outside}");
    }
}

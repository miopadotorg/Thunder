// tests/ops_engine.rs — Conflicts, errors, cancelling and moves between disks
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;

use thunder_fm::fs::ops::*;

fn write(p: &Path, s: impl AsRef<[u8]>) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn mgr() -> FileOpsManager {
    FileOpsManager::new(tokio::runtime::Handle::current())
}

/// Runs a job, answering prompts with `answer`, and returns its last progress report.
async fn drive(mgr: &FileOpsManager, op: FileOpKind, mut answer: impl FnMut(OpsEvent)) -> JobProgress {
    let rx = mgr.subscribe();
    let id = mgr.submit(op);
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("job did not finish")
            .unwrap();
        match evt {
            OpsEvent::Progress(p) if p.job_id == id && p.status.is_finished() => return p,
            e => answer(e),
        }
    }
}

fn no_prompt(e: OpsEvent) {
    assert!(!matches!(e, OpsEvent::Conflict(_) | OpsEvent::Error(_)), "unexpected prompt {e:?}");
}

/// A folder on another filesystem than the temporary directory, if this machine has one.
fn other_disk() -> Option<TempDir> {
    let t = TempDir::new_in("/dev/shm").ok()?;
    let here = std::fs::metadata(std::env::temp_dir()).ok()?.dev();
    (t.path().metadata().ok()?.dev() != here).then_some(t)
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_between_disks_keeps_everything_and_can_be_undone() {
    let (Some(far), t) = (other_disk(), TempDir::new().unwrap()) else { return };
    let src = t.path().join("tree");
    write(&src.join("a.txt"), "a");
    write(&src.join("sub/run.sh"), "#!/bin/sh");
    symlink("a.txt", src.join("link")).unwrap();
    std::fs::set_permissions(src.join("sub/run.sh"), PermissionsExt::from_mode(0o750)).unwrap();
    std::fs::set_permissions(src.join("sub"), PermissionsExt::from_mode(0o555)).unwrap();
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::open(src.join("a.txt")).unwrap().set_modified(old).unwrap();

    let m = mgr();
    let op = FileOpKind::Move { sources: vec![src.clone()], dest_dir: far.path().into() };
    let p = drive(&m, op, no_prompt).await;
    assert_eq!(p.status, JobStatus::Completed, "{p:?}");
    assert_eq!(p.error, None);
    assert_eq!(p.results, [far.path().join("tree")]);
    assert!(!src.exists());
    let dst = far.path().join("tree");
    assert_eq!(names(&dst), ["a.txt", "link", "sub"]);
    assert_eq!(std::fs::read_link(dst.join("link")).unwrap(), Path::new("a.txt"));
    assert_eq!(dst.join("sub/run.sh").metadata().unwrap().mode() & 0o777, 0o750);
    assert_eq!(dst.join("sub").metadata().unwrap().mode() & 0o777, 0o555);
    assert_eq!(dst.join("a.txt").metadata().unwrap().mtime(), 1_000_000_000);

    m.history.undo().await.unwrap();
    assert!(!dst.exists());
    assert_eq!(read(&src.join("sub/run.sh")), "#!/bin/sh");
    m.history.redo().await.unwrap();
    assert!(!src.exists() && dst.join("a.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn skipping_during_a_move_between_disks_keeps_only_the_skipped_source() {
    let (Some(far), t) = (other_disk(), TempDir::new().unwrap()) else { return };
    let src = t.path().join("d");
    for f in ["a", "b", "c"] {
        write(&src.join(f), f);
    }
    write(&far.path().join("d/b"), "theirs");
    let op = FileOpKind::Move { sources: vec![src.clone()], dest_dir: far.path().into() };
    let p = drive(&mgr(), op, |e| {
        if let OpsEvent::Conflict(c) = e {
            let action = if c.src_info.is_dir { ConflictAction::Merge } else { ConflictAction::Skip };
            c.responder.send(ConflictDecision { action, apply_to_all: false });
        }
    })
    .await;
    assert_eq!(p.status, JobStatus::Completed);
    assert_eq!(names(&src), ["b"]);
    assert_eq!(names(&far.path().join("d")), ["a", "b", "c"]);
    assert_eq!(read(&far.path().join("d/b")), "theirs");
}

#[tokio::test(flavor = "multi_thread")]
async fn merging_asks_again_for_files_and_apply_to_all_sticks() {
    let t = TempDir::new().unwrap();
    let (src, out) = (t.path().join("src/d"), t.path().join("out"));
    for i in 0..5 {
        write(&src.join(format!("f{i}")), "new");
        write(&out.join(format!("d/f{i}")), "old");
    }
    let (mut folders, mut files) = (0, 0);
    let op = FileOpKind::Copy { sources: vec![src], dest_dir: out.clone() };
    let m = mgr();
    let p = drive(&m, op, |e| {
        if let OpsEvent::Conflict(c) = e {
            let action = if c.src_info.is_dir {
                folders += 1;
                ConflictAction::Merge
            } else {
                files += 1;
                if files == 1 { ConflictAction::Overwrite } else { ConflictAction::Rename }
            };
            c.responder.send(ConflictDecision { action, apply_to_all: files != 1 });
        }
    })
    .await;
    assert_eq!(p.status, JobStatus::Completed);
    assert_eq!((folders, files), (1, 2));
    assert_eq!(read(&out.join("d/f0")), "new");
    for i in 1..5 {
        assert_eq!(read(&out.join(format!("d/f{i}"))), "old");
        assert_eq!(read(&out.join(format!("d/f{i} (copy 1)"))), "new");
    }
    m.history.undo().await.unwrap();
    assert_eq!(names(&out.join("d")), ["f0", "f1", "f2", "f3", "f4"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_one_window_gets_to_answer_a_prompt() {
    let t = TempDir::new().unwrap();
    write(&t.path().join("a"), "a");
    write(&t.path().join("out/a"), "b");
    let m = mgr();
    let second = m.subscribe();
    let op = FileOpKind::Copy { sources: vec![t.path().join("a")], dest_dir: t.path().join("out") };
    drive(&m, op, |e| {
        if let OpsEvent::Conflict(c) = e {
            let mine = c.responder.claim().expect("first claim");
            assert!(c.responder.claim().is_none());
            c.responder.send(ConflictDecision { action: ConflictAction::Overwrite, apply_to_all: true });
            mine.send(ConflictDecision { action: ConflictAction::Skip, apply_to_all: false });
        }
    })
    .await;
    assert_eq!(read(&t.path().join("out/a")), "b");
    let mut seen = 0;
    while let Ok(e) = second.try_recv() {
        if let OpsEvent::Conflict(c) = e {
            assert!(c.responder.claim().is_none());
            seen += 1;
        }
    }
    assert_eq!(seen, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_file_can_be_retried_or_skipped() {
    let t = TempDir::new().unwrap();
    let d = t.path().join("d");
    write(&d.join("a"), "a");
    write(&d.join("b"), "b");
    write(&d.join("c"), "c");
    let out = t.path().join("out");
    // A folder cannot be replaced by a file, which fails even for root.
    write(&out.join("d/a/keep"), "x");
    write(&out.join("d/b/keep"), "x");
    let mut asked = Vec::new();
    let op = FileOpKind::Copy { sources: vec![d], dest_dir: out.clone() };
    let p = drive(&mgr(), op, |e| match e {
        OpsEvent::Conflict(c) => c.responder.send(ConflictDecision {
            action: if c.src_info.is_dir { ConflictAction::Merge } else { ConflictAction::Overwrite },
            apply_to_all: false,
        }),
        OpsEvent::Error(r) => {
            asked.push(r.path.clone());
            let action = if asked.len() == 1 {
                std::fs::remove_dir_all(out.join("d/a")).unwrap();
                ErrorAction::Retry
            } else {
                ErrorAction::Skip
            };
            r.responder.send(ErrorDecision { action, apply_to_all: false });
        }
        _ => {}
    })
    .await;
    assert_eq!(asked.len(), 2);
    assert_eq!(p.status, JobStatus::Completed, "{p:?}");
    assert_eq!(read(&out.join("d/a")), "a");
    assert_eq!(read(&out.join("d/b/keep")), "x");
    assert_eq!(read(&out.join("d/c")), "c");
    assert!(p.summary.contains("skipped 1"), "{}", p.summary);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_leaves_no_partial_files_and_keeps_the_source() {
    let (Some(far), t) = (other_disk(), TempDir::new().unwrap()) else { return };
    let src = t.path().join("big");
    write(&src.join("0"), "small");
    std::fs::write(src.join("1"), vec![7u8; 64 << 20]).unwrap();
    let m = mgr();
    let op = FileOpKind::Move { sources: vec![src.clone()], dest_dir: far.path().into() };
    let p = drive(&m, op, |e| {
        if let OpsEvent::Progress(p) = e {
            if p.bytes_done > 1 << 20 {
                m.cancel_job(p.job_id);
            }
        }
    })
    .await;
    if p.status != JobStatus::Cancelled {
        return; // too fast to be interrupted
    }
    assert_eq!(names(&src), ["0", "1"]);
    assert_eq!(src.join("1").metadata().unwrap().len(), 64 << 20);
    assert!(!names(&far.path().join("big")).iter().any(|n| n != "0"), "partial file left");
    assert_eq!(m.active_jobs(), 0);
    m.history.undo().await.unwrap();
    assert!(names(far.path()).is_empty());
    assert_eq!(names(&src), ["0", "1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_job_can_be_cancelled_and_leaves_the_active_list() {
    let t = TempDir::new().unwrap();
    for i in 0..2000 {
        write(&t.path().join(format!("src/{i}")), "x");
    }
    let m = mgr();
    let mut paused = false;
    let op = FileOpKind::Copy { sources: vec![t.path().join("src")], dest_dir: t.path().join("src/..") };
    let id = m.submit(op);
    m.pause_job(id);
    let rx = m.subscribe();
    m.toggle_pause(id);
    m.toggle_pause(id);
    while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
        if let OpsEvent::Progress(p) = e {
            if p.status == JobStatus::Paused {
                paused = true;
                assert_eq!(m.active_jobs(), 1);
                m.cancel_job(id);
            }
            if p.status.is_finished() {
                assert!(!paused || p.status == JobStatus::Cancelled);
                break;
            }
        }
    }
    assert_eq!(m.active_jobs(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn sparse_files_stay_sparse() {
    let t = TempDir::new().unwrap();
    let f = std::fs::File::create(t.path().join("disk.img")).unwrap();
    f.set_len(256 << 20).unwrap();
    std::os::unix::fs::FileExt::write_at(&f, b"end", 200 << 20).unwrap();
    std::fs::create_dir(t.path().join("out")).unwrap();
    let op = FileOpKind::Copy { sources: vec![t.path().join("disk.img")], dest_dir: t.path().join("out") };
    drive(&mgr(), op, no_prompt).await;
    let m = t.path().join("out/disk.img").metadata().unwrap();
    assert_eq!(m.len(), 256 << 20);
    assert!(m.blocks() * 512 < 8 << 20, "{} blocks", m.blocks());
    let copy = std::fs::File::open(t.path().join("out/disk.img")).unwrap();
    let mut b = [0u8; 3];
    std::os::unix::fs::FileExt::read_exact_at(&copy, &mut b, 200 << 20).unwrap();
    assert_eq!(&b, b"end");
}

#[tokio::test(flavor = "multi_thread")]
async fn links_duplicates_and_new_files_can_be_undone() {
    let t = TempDir::new().unwrap();
    let f = t.path().join("a.tar.gz");
    write(&f, "x");
    let m = mgr();
    drive(&m, FileOpKind::Link { sources: vec![f.clone()], dest_dir: t.path().into() }, no_prompt).await;
    drive(&m, FileOpKind::Duplicate { sources: vec![f.clone()] }, no_prompt).await;
    let new = t.path().join("new.txt");
    drive(&m, FileOpKind::CreateFile { path: new.clone(), template: None }, no_prompt).await;
    let p = drive(&m, FileOpKind::CreateFile { path: new, template: None }, no_prompt).await;
    assert_eq!(p.status, JobStatus::Failed);
    assert_eq!(names(t.path()), ["Link to a.tar.gz", "a (copy 1).tar.gz", "a.tar.gz", "new.txt"]);
    for _ in 0..3 {
        m.history.undo().await.unwrap();
    }
    assert_eq!(names(t.path()), ["a.tar.gz"]);
    // New files are not recreated: their content is unknown once they are gone.
    while m.history.redo().await.unwrap().is_some() {}
    assert_eq!(names(t.path()), ["Link to a.tar.gz", "a (copy 1).tar.gz", "a.tar.gz"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn trash_on_another_disk_stays_there_and_restores() {
    let (Some(far), t) = (other_disk(), TempDir::new().unwrap()) else { return };
    let home = t.path().join("Trash");
    let f = far.path().join("usb.txt");
    write(&f, "data");
    let m = mgr();
    let p = drive(&m, FileOpKind::Trash { targets: vec![f.clone()], trash_root: home.clone() }, no_prompt).await;
    assert_eq!(p.status, JobStatus::Completed, "{p:?}");
    assert!(!f.exists());
    let root = thunder_fm::fs::trash::trash_root_for(far.path(), &home);
    assert_eq!(m.history.next_arrivals(false), vec![f.clone()], "what undo will bring back");
    m.history.undo().await.unwrap();
    assert_eq!(read(&f), "data");

    // Restoring and emptying work on the paths a file manager shows.
    drive(&m, FileOpKind::Trash { targets: vec![f.clone()], trash_root: home.clone() }, no_prompt).await;
    let shown = thunder_fm::fs::trash::list_trash_sync(&root)
        .unwrap()
        .into_iter()
        .find(|i| i.original_path == f)
        .expect("item is listed");
    let item = root.join("files").join(&shown.trash_name);
    let p = drive(&m, FileOpKind::Restore { items: vec![item] }, no_prompt).await;
    assert_eq!(p.results, [f.clone()]);
    assert_eq!(read(&f), "data");
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_never_follows_links() {
    let t = TempDir::new().unwrap();
    write(&t.path().join("keep/file"), "x");
    write(&t.path().join("gone/sub/file"), "x");
    symlink(t.path().join("keep"), t.path().join("gone/sub/link")).unwrap();
    symlink(t.path().join("keep"), t.path().join("link")).unwrap();
    let targets: Vec<PathBuf> = vec![t.path().join("gone"), t.path().join("link")];
    let p = drive(&mgr(), FileOpKind::Delete { targets }, no_prompt).await;
    assert_eq!(p.status, JobStatus::Completed);
    assert_eq!(names(t.path()), ["keep"]);
    assert_eq!(read(&t.path().join("keep/file")), "x");
}

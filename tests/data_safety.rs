// tests/data_safety.rs — Regression tests for bugs that destroyed or misplaced user data
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;

use thunder_fm::fs::history::{UndoEntry, UndoHistory};
use thunder_fm::fs::ops::{ConflictAction, FileOpKind, FileOpsManager, JobProgress, JobStatus, OpsEvent};
use thunder_fm::fs::renamer::{execute_renames_sync, preview_renames, RenameRule, RenameStatus};
use thunder_fm::fs::trash::{move_to_trash, restore_from_trash};
use thunder_fm::fs::{FileEntry, FileKind};

fn write(p: &Path, s: &str) {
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

fn entry(path: PathBuf) -> FileEntry {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    FileEntry {
        is_hidden: name.starts_with('.'),
        name,
        path,
        kind: FileKind::Regular,
        is_dir: false,
        size_bytes: 1,
        modified_ts: 1_700_000_000,
        mode: 0o644,
        mime: "text/plain".into(),
        icon_name: "text-x-generic".into(),
        symlink_target: None,
        is_executable: false,
    }
}

async fn run(mgr: &FileOpsManager, op: FileOpKind, policy: Option<ConflictAction>) -> JobProgress {
    let rx = mgr.subscribe();
    let id = mgr.submit_with_policy(op, policy);
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("job did not finish")
            .unwrap();
        if let OpsEvent::Progress(p) = evt {
            if p.job_id == id
                && matches!(p.status, JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled)
            {
                return p;
            }
        }
    }
}

fn mgr() -> FileOpsManager {
    FileOpsManager::new(tokio::runtime::Handle::current())
}

#[tokio::test(flavor = "multi_thread")]
async fn copy_into_same_folder_never_truncates_the_source() {
    let t = TempDir::new().unwrap();
    let f = t.path().join("report.txt");
    write(&f, "precious");
    for policy in [ConflictAction::Overwrite, ConflictAction::Merge, ConflictAction::Skip] {
        let op = FileOpKind::Copy { sources: vec![f.clone()], dest_dir: t.path().into() };
        run(&mgr(), op, Some(policy)).await;
        assert_eq!(read(&f), "precious", "{policy:?}");
    }
    assert!(names(t.path()).len() >= 2, "pasting in the same folder should make a duplicate");
}

#[tokio::test(flavor = "multi_thread")]
async fn undoing_a_copy_only_removes_what_the_copy_created() {
    let t = TempDir::new().unwrap();
    let (src, dst) = (t.path().join("src"), t.path().join("dst"));
    write(&src.join("a.txt"), "new a");
    write(&src.join("album/new.txt"), "new");
    write(&dst.join("a.txt"), "old a");
    write(&dst.join("album/old.txt"), "old");
    let m = mgr();

    let op = FileOpKind::Copy { sources: vec![src.join("a.txt")], dest_dir: dst.clone() };
    run(&m, op, Some(ConflictAction::Skip)).await;
    let _ = m.history.undo().await;
    assert_eq!(read(&dst.join("a.txt")), "old a", "skip + undo removed the user's file");

    let op = FileOpKind::Copy { sources: vec![src.join("a.txt")], dest_dir: dst.clone() };
    run(&m, op, Some(ConflictAction::Rename)).await;
    m.history.undo().await.unwrap();
    assert_eq!(names(&dst), ["a.txt", "album"], "rename + undo should remove only the renamed copy");

    let op = FileOpKind::Copy { sources: vec![src.join("album")], dest_dir: dst.clone() };
    run(&m, op, Some(ConflictAction::Merge)).await;
    assert_eq!(names(&dst.join("album")), ["new.txt", "old.txt"]);
    m.history.undo().await.unwrap();
    assert_eq!(names(&dst.join("album")), ["old.txt"], "merge + undo removed the whole folder");
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_a_folder_onto_an_existing_one_merges() {
    let t = TempDir::new().unwrap();
    let (src, dst) = (t.path().join("src"), t.path().join("dst"));
    write(&src.join("album/new.txt"), "new");
    write(&src.join("album/both.txt"), "from src");
    write(&dst.join("album/old.txt"), "old");
    write(&dst.join("album/both.txt"), "from dst");
    let m = mgr();
    let op = FileOpKind::Move { sources: vec![src.join("album")], dest_dir: dst.clone() };
    let p = run(&m, op, Some(ConflictAction::Merge)).await;
    assert_eq!(p.status, JobStatus::Completed, "{:?}", p.error);
    assert_eq!(names(&dst.join("album")), ["both.txt", "new.txt", "old.txt"]);
    assert_eq!(read(&dst.join("album/old.txt")), "old");
}

#[tokio::test(flavor = "multi_thread")]
async fn overwriting_moves_keep_unrelated_files_in_the_target_folder() {
    let t = TempDir::new().unwrap();
    let (src, dst) = (t.path().join("src"), t.path().join("dst"));
    write(&src.join("album/both.txt"), "from src");
    write(&dst.join("album/only-here.txt"), "keep me");
    write(&dst.join("album/both.txt"), "from dst");
    let op = FileOpKind::Move { sources: vec![src.join("album")], dest_dir: dst.clone() };
    run(&mgr(), op, Some(ConflictAction::Overwrite)).await;
    assert_eq!(read(&dst.join("album/only-here.txt")), "keep me");
    assert_eq!(read(&dst.join("album/both.txt")), "from src");
    assert!(!src.join("album").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_only_replaced_files_does_not_offer_to_undo_an_older_operation() {
    let t = TempDir::new().unwrap();
    let (src, dst) = (t.path().join("src"), t.path().join("dst"));
    write(&src.join("a.txt"), "new");
    write(&dst.join("a.txt"), "old");
    write(&dst.join("b.txt"), "b");
    let m = mgr();
    let p = run(&m, FileOpKind::Rename { from: dst.join("b.txt"), to: dst.join("c.txt") }, None).await;
    assert!(p.undoable);
    let op = FileOpKind::Copy { sources: vec![src.join("a.txt")], dest_dir: dst.clone() };
    let p = run(&m, op, Some(ConflictAction::Overwrite)).await;
    assert_eq!(read(&dst.join("a.txt")), "new");
    assert!(!p.undoable);
    assert_eq!(p.summary, "Copied “a.txt”, replaced 1 file");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_cannot_be_copied_or_moved_into_itself() {
    let t = TempDir::new().unwrap();
    let a = t.path().join("a");
    write(&a.join("f.txt"), "x");
    std::fs::create_dir_all(a.join("inner")).unwrap();
    for op in [
        FileOpKind::Copy { sources: vec![a.clone()], dest_dir: a.clone() },
        FileOpKind::Copy { sources: vec![a.clone()], dest_dir: a.join("inner") },
        FileOpKind::Move { sources: vec![a.clone()], dest_dir: a.join("inner") },
    ] {
        let p = run(&mgr(), op, Some(ConflictAction::Merge)).await;
        assert_eq!(p.status, JobStatus::Failed);
        assert_eq!(names(&a), ["f.txt", "inner"]);
        assert!(names(&a.join("inner")).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overwriting_a_symlink_replaces_the_link_not_its_target() {
    let t = TempDir::new().unwrap();
    let (src, dst) = (t.path().join("src/n.txt"), t.path().join("dst/n.txt"));
    let outside = t.path().join("outside.txt");
    write(&src, "new");
    write(&outside, "do not touch");
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, &dst).unwrap();
    let op = FileOpKind::Copy { sources: vec![src], dest_dir: t.path().join("dst") };
    run(&mgr(), op, Some(ConflictAction::Overwrite)).await;
    assert_eq!(read(&outside), "do not touch");
    assert_eq!(read(&dst), "new");
}

#[tokio::test(flavor = "multi_thread")]
async fn creating_a_folder_that_exists_is_an_error_and_not_undoable() {
    let t = TempDir::new().unwrap();
    let d = t.path().join("existing");
    std::fs::create_dir(&d).unwrap();
    let m = mgr();
    let p = run(&m, FileOpKind::Mkdir { path: d.clone() }, None).await;
    assert_eq!(p.status, JobStatus::Failed);
    let _ = m.history.undo().await;
    assert!(d.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn undo_never_overwrites_a_file_that_took_the_old_name() {
    let t = TempDir::new().unwrap();
    let (a, b) = (t.path().join("a"), t.path().join("b"));
    write(&b, "renamed file");
    write(&a, "newer file");
    for e in [
        UndoEntry::Rename { from: a.clone(), to: b.clone() },
        UndoEntry::Move { pairs: vec![(a.clone(), b.clone())] },
        UndoEntry::BulkRename { pairs: vec![(a.clone(), b.clone())] },
    ] {
        let h = UndoHistory::new();
        h.push(e);
        assert!(h.undo().await.is_err());
        assert_eq!(read(&a), "newer file");
        assert_eq!(read(&b), "renamed file");
        assert_eq!(names(t.path()), ["a", "b"], "no stray temporary files");
        assert!(h.can_undo(), "a failed undo must stay available for another try");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restoring_never_overwrites_a_newer_file() {
    let t = TempDir::new().unwrap();
    let root = t.path().join("Trash");
    let f = t.path().join("note.txt");
    write(&f, "old");
    let item = move_to_trash(&f, &root).await.unwrap();
    write(&f, "newer");
    let _ = restore_from_trash(&root, &item.trash_name).await;
    assert_eq!(read(&f), "newer");
}

#[test]
fn bulk_rename_onto_an_unchanged_selected_file_is_a_collision() {
    let t = TempDir::new().unwrap();
    let (a, b) = (t.path().join("a.txt"), t.path().join("b.txt"));
    write(&a, "A");
    write(&b, "B");
    let rule = RenameRule {
        find_pattern: "^a".into(),
        replace_with: "b".into(),
        ..Default::default()
    };
    let pv = preview_renames(&[entry(a.clone()), entry(b.clone())], &rule).unwrap();
    assert_eq!(pv[0].status, RenameStatus::Collision);
    let _ = execute_renames_sync(&pv);
    assert_eq!(read(&a), "A");
    assert_eq!(read(&b), "B");
}

#[test]
fn bulk_rename_rolls_back_when_a_target_appears_after_the_preview() {
    let t = TempDir::new().unwrap();
    for n in ["1.txt", "2.txt"] {
        write(&t.path().join(n), n);
    }
    let rule = RenameRule {
        find_pattern: "^".into(),
        replace_with: "x".into(),
        ..Default::default()
    };
    let es = [entry(t.path().join("1.txt")), entry(t.path().join("2.txt"))];
    let pv = preview_renames(&es, &rule).unwrap();
    write(&t.path().join("x2.txt"), "someone else's");
    assert!(execute_renames_sync(&pv).is_err());
    assert_eq!(names(t.path()), ["1.txt", "2.txt", "x2.txt"]);
    assert_eq!(read(&t.path().join("x2.txt")), "someone else's");
}

#[tokio::test(flavor = "multi_thread")]
async fn copied_links_can_be_undone() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    std::fs::create_dir_all(src.join("dir")).unwrap();
    std::fs::create_dir(&dst).unwrap();
    write(&src.join("a.txt"), "a");
    let link = |to: &str, name: &str| std::os::unix::fs::symlink(to, src.join(name)).unwrap();
    link("a.txt", "file link");
    link("dir", "dir link");
    link("nowhere", "broken link");
    let sources = ["a.txt", "file link", "dir link", "broken link", "dir"].map(|n| src.join(n)).to_vec();

    let m = mgr();
    run(&m, FileOpKind::Copy { sources, dest_dir: dst.clone() }, None).await;
    assert_eq!(names(&dst).len(), 5);
    m.history.undo().await.unwrap();
    assert_eq!(names(&dst), Vec::<String>::new());
    m.history.redo().await.unwrap();
    assert_eq!(names(&dst).len(), 5);
}

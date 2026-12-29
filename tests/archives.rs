// tests/archives.rs — Archives made by other programs, hostile archives, and round trips
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use thunder_fm::error::ThunderError;
use thunder_fm::fs::archive::*;

fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Runs a tool in `dir`; false when it is not installed.
fn tool(dir: &Path, cmd: &str) -> bool {
    let out = Command::new("sh").arg("-c").arg(cmd).current_dir(dir).output().unwrap();
    if !out.status.success() {
        eprintln!("skipped {cmd}: {}", String::from_utf8_lossy(&out.stderr));
    }
    out.status.success()
}

fn sample(t: &TempDir) -> (PathBuf, String) {
    let long = format!("{}/{}.txt", "deep".repeat(30), "n".repeat(200));
    let d = t.path().join("tree");
    write(&d.join(&long), "long");
    write(&d.join("ü nicode.txt"), "uni");
    write(&d.join("run.sh"), "#!/bin/sh");
    std::fs::create_dir(d.join("empty")).unwrap();
    std::fs::set_permissions(d.join("run.sh"), PermissionsExt::from_mode(0o755)).unwrap();
    symlink("run.sh", d.join("link")).unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_234_567_890);
    std::fs::File::open(d.join("run.sh")).unwrap().set_modified(old).unwrap();
    (d, long)
}

fn check(root: &Path, long: &str, what: &str) {
    assert_eq!(read(&root.join(long)), "long", "{what}");
    assert_eq!(read(&root.join("ü nicode.txt")), "uni", "{what}");
    assert!(root.join("empty").is_dir(), "{what}");
    let m = root.join("run.sh").metadata().unwrap();
    assert_eq!((m.mode() & 0o777, m.mtime()), (0o755, 1_234_567_890), "{what}");
    assert_eq!(std::fs::read_link(root.join("link")).unwrap(), Path::new("run.sh"), "{what}");
}

#[test]
fn archives_from_other_tools_keep_names_modes_times_and_links() {
    let t = TempDir::new().unwrap();
    let (_, long) = sample(&t);
    let mut tested = 0;
    for (file, cmd) in [
        ("gnu.tar", "tar --format=gnu -cf gnu.tar tree"),
        ("pax.tar.gz", "tar --format=pax -czf pax.tar.gz tree"),
        ("x.tar.xz", "tar -cJf x.tar.xz tree"),
        ("b.tar.bz2", "tar -cjf b.tar.bz2 tree"),
        ("z.tar.zst", "tar --zstd -cf z.tar.zst tree"),
        ("info.zip", "zip -qry info.zip tree"),
    ] {
        if !tool(t.path(), cmd) {
            continue;
        }
        tested += 1;
        let ar = t.path().join(file);
        let top = list_archive_dir_sync(&ar, "").unwrap();
        assert_eq!(top.len(), 1, "{file}");
        let mut inner: Vec<_> =
            list_archive_dir_sync(&ar, "tree").unwrap().into_iter().map(|e| (e.name, e.is_dir)).collect();
        inner.sort();
        assert_eq!(inner.len(), 5, "{file}: {inner:?}");
        assert!(inner.contains(&("empty".into(), true)), "{file}: {inner:?}");

        let out = t.path().join(format!("out-{file}"));
        std::fs::create_dir(&out).unwrap();
        let got = extract_to_new(&ar, &out, &mut |_, _| true).unwrap();
        assert_eq!(got, out.join("tree"));
        check(&got, &long, file);
        // Again: nothing is replaced.
        assert_eq!(extract_to_new(&ar, &out, &mut |_, _| true).unwrap(), out.join("tree (1)"));
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2, "staging folder left behind");
    }
    assert!(tested >= 2, "neither tar nor zip is installed");
}

#[test]
fn every_format_we_write_can_be_read_back_and_by_other_tools() {
    let t = TempDir::new().unwrap();
    let (d, long) = sample(&t);
    for ext in CREATABLE {
        let ar = t.path().join(format!("made.{ext}"));
        create_archive(&[d.clone()], &ar, &mut |_, _| true).unwrap();
        let out = t.path().join(format!("back-{ext}"));
        assert!(extract_archive_sync(&ar, &out).unwrap() >= 6, "{ext}");
        check(&out.join("tree"), &long, ext);
        assert!(matches!(
            create_archive(&[d.clone()], &ar, &mut |_, _| true),
            Err(ThunderError::AlreadyExists(_))
        ));

        let theirs = t.path().join(format!("theirs-{ext}"));
        std::fs::create_dir(&theirs).unwrap();
        let cmd = if *ext == "zip" {
            format!("unzip -q ../made.{ext}")
        } else {
            format!("tar -xf ../made.{ext}")
        };
        if tool(&theirs, &cmd) {
            check(&theirs.join("tree"), &long, &format!("{ext} by other tool"));
        }
    }
}

fn tar_with(path: &Path, build: impl Fn(&mut tar::Builder<std::fs::File>)) {
    let mut b = tar::Builder::new(std::fs::File::create(path).unwrap());
    build(&mut b);
    b.finish().unwrap();
}

fn header(kind: tar::EntryType, name: &str, size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    // Written directly, because the setter refuses `..`.
    h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
    h.set_entry_type(kind);
    h.set_mode(0o644);
    h.set_size(size);
    h.set_cksum();
    h
}

#[test]
fn hostile_archives_cannot_write_outside() {
    let t = TempDir::new().unwrap();
    let outside = t.path().join("outside");
    write(&outside.join("file"), "original");
    let out = t.path().join("a/out");
    std::fs::create_dir_all(&out).unwrap();
    let ar = t.path().join("evil.tar");

    tar_with(&ar, |b| {
        b.append(&header(tar::EntryType::Regular, "../escaped", 1), &b"x"[..]).unwrap();
    });
    assert!(matches!(extract_to_new(&ar, &out, &mut |_, _| true), Err(ThunderError::ArchiveTraversal(_))));

    // A link to a folder outside, then a file "inside" that link.
    tar_with(&ar, |b| {
        let mut h = header(tar::EntryType::Symlink, "d", 0);
        h.set_link_name(&outside).unwrap();
        h.set_cksum();
        b.append(&h, std::io::empty()).unwrap();
        b.append(&header(tar::EntryType::Regular, "d/file", 3), &b"bad"[..]).unwrap();
    });
    let _ = extract_to_new(&ar, &out, &mut |_, _| true);
    assert_eq!(read(&outside.join("file")), "original");

    // A hard link to a file outside, then a write to it.
    tar_with(&ar, |b| {
        let mut h = header(tar::EntryType::Link, "h", 0);
        h.as_old_mut().linkname[..18].copy_from_slice(b"../../outside/file");
        h.set_cksum();
        b.append(&h, std::io::empty()).unwrap();
        b.append(&header(tar::EntryType::Regular, "h", 3), &b"bad"[..]).unwrap();
    });
    assert!(extract_to_new(&ar, &out, &mut |_, _| true).is_err());
    assert_eq!(read(&outside.join("file")), "original");
    assert!(!t.path().join("a/escaped").exists());

    let left: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.iter().all(|n| !n.to_string_lossy().starts_with(".thunder-")), "{left:?}");
}

#[test]
fn single_members_and_plain_compressed_files() {
    let t = TempDir::new().unwrap();
    let (d, _) = sample(&t);
    let ar = t.path().join("a.tar.gz");
    create_archive(&[d], &ar, &mut |_, _| true).unwrap();
    let out = t.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let wanted = ["tree/run.sh".to_string(), "tree/empty".to_string()];
    let got = extract_members(&ar, &wanted, &out, &mut |_, _| true).unwrap();
    assert_eq!(got, [out.join("run.sh"), out.join("empty")]);
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);

    let notes = t.path().join("notes.txt.gz");
    let mut enc = flate2::write::GzEncoder::new(std::fs::File::create(&notes).unwrap(), Default::default());
    std::io::Write::write_all(&mut enc, b"hello").unwrap();
    enc.finish().unwrap();
    let l = list_archive_dir_sync(&notes, "").unwrap();
    assert_eq!((l[0].name.as_str(), l[0].size_bytes), ("notes.txt", 5));
    assert_eq!(read(&extract_to_new(&notes, &out, &mut |_, _| true).unwrap()), "hello");
}

#[test]
fn cancelling_and_corrupt_archives_leave_nothing_behind() {
    let t = TempDir::new().unwrap();
    let (d, _) = sample(&t);
    let ar = t.path().join("a.zip");
    let work = t.path().join("work");
    std::fs::create_dir(&work).unwrap();
    assert!(matches!(
        create_archive(&[d.clone()], &work.join("x.zip"), &mut |_, _| false),
        Err(ThunderError::Cancelled)
    ));
    create_archive(&[d.clone()], &ar, &mut |_, _| true).unwrap();
    let mut n = 0;
    let res = extract_to_new(&ar, &work, &mut |name, _| {
        n += name.is_some() as u32;
        n < 3
    });
    assert!(matches!(res, Err(ThunderError::Cancelled)), "{res:?}");

    let tgz = t.path().join("cut.tar.gz");
    create_archive(&[d], &tgz, &mut |_, _| true).unwrap();
    let bytes = std::fs::read(&tgz).unwrap();
    std::fs::write(&tgz, &bytes[..bytes.len() / 2]).unwrap();
    assert!(extract_to_new(&tgz, &work, &mut |_, _| true).is_err());
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);
}

#[test]
fn links_that_are_compressed_themselves_stay_links() {
    let t = TempDir::new().unwrap();
    write(&t.path().join("dir/inside.txt"), "x");
    symlink("dir", t.path().join("dir link")).unwrap();
    symlink("nowhere", t.path().join("broken link")).unwrap();
    let sources = [t.path().join("dir link"), t.path().join("broken link")];
    for name in ["a.tar.gz", "a.zip"] {
        let archive = t.path().join(name);
        create_archive(&sources, &archive, &mut |_, _| true).unwrap();
        let out = t.path().join(format!("out of {name}"));
        extract_archive_sync(&archive, &out).unwrap();
        assert_eq!(std::fs::read_link(out.join("dir link")).unwrap(), Path::new("dir"), "{name}");
        assert_eq!(std::fs::read_link(out.join("broken link")).unwrap(), Path::new("nowhere"), "{name}");
    }
}

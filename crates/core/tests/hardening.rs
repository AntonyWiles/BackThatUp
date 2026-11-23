//! Ignore rules, locking, interrupted-backup cleanup, forget + prune,
//! test restore and repair.

use std::fs;
use std::path::PathBuf;

use btu_core::forget::{self, Policy};
use btu_core::{Compression, Ignore, Repo, backup, testrestore, verify};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("btu-h-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn none(_: &backup::Progress) {}

fn paths(snap: &btu_core::Snapshot) -> Vec<&str> {
    snap.entries.iter().map(|e| e.path.as_str()).collect()
}

#[test]
fn ignore_rules_leave_things_out() {
    let t = TempDir::new("ignore");
    let src = t.0.join("src");
    fs::create_dir_all(src.join("proj/node_modules/pkg")).unwrap();
    fs::create_dir_all(src.join("build")).unwrap();
    fs::write(src.join("proj/node_modules/pkg/index.js"), b"x").unwrap();
    fs::write(src.join("proj/main.rs"), b"fn main() {}").unwrap();
    fs::write(src.join("proj/scratch.TMP"), b"t").unwrap();
    fs::write(src.join("proj/keep.tmp"), b"k").unwrap();
    fs::write(src.join("build/out.o"), b"o").unwrap();
    fs::write(src.join("big.bin"), vec![1u8; 5000]).unwrap();

    let mut ig = Ignore::new();
    ig.add_lines("node_modules/\n*.tmp\n!keep.tmp\n/build\n# comment\n")
        .unwrap();
    ig.max_size = Some(4096);

    let mut repo = Repo::init(&t.0.join("repo"), Compression::None).unwrap();
    let (_, snap, s) = backup::backup(&mut repo, &src, &ig, &mut none).unwrap();
    assert_eq!(paths(&snap), vec!["proj", "proj/keep.tmp", "proj/main.rs"]);
    assert_eq!(s.excluded, 4, "node_modules, scratch.TMP, build, big.bin");
    assert_eq!(snap.ignore, ig, "rules are recorded in the snapshot");
}

#[test]
fn same_size_rewrite_in_the_same_clock_tick_is_not_missed() {
    use btu_core::snapshot::ChunkId;
    use std::time::{Duration, SystemTime};

    let t = TempDir::new("racy");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let doc = src.join("doc.txt");
    let old = src.join("old.txt");
    fs::write(&doc, b"v0").unwrap();
    fs::write(&old, b"stable").unwrap();
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    let mtime = fs::metadata(&doc).unwrap().modified().unwrap();

    let mut repo = Repo::init(&t.0.join("repo"), Compression::None).unwrap();
    backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();

    // Same size, same modified time, new content: what a second write
    // within one clock tick of the first looks like.
    fs::write(&doc, b"v1").unwrap();
    fs::File::options()
        .write(true)
        .open(&doc)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(s.unchanged_files, 1, "old.txt is trusted, doc.txt is re-read");
    let e = snap.entries.iter().find(|e| e.path == "doc.txt").unwrap();
    assert_eq!(e.chunks, vec![ChunkId::of(b"v1")], "the new content was stored");
}

#[test]
fn lock_is_exclusive_and_released() {
    let t = TempDir::new("lock");
    let repo = Repo::init(&t.0.join("repo"), Compression::None).unwrap();
    let held = repo.lock("backup").unwrap();
    let err = repo.lock("prune").err().expect("second lock must fail");
    assert!(err.to_string().contains("busy"), "{err}");
    assert!(err.to_string().contains("backup by process"), "{err}");

    // A backup can't start while something else holds the lock.
    let mut repo2 = Repo::open(&t.0.join("repo")).unwrap();
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    assert!(backup::backup(&mut repo2, &src, &Ignore::new(), &mut none).is_err());

    drop(held);
    assert!(repo.lock("prune").is_ok());
}

#[test]
fn interrupted_backup_leftovers_are_cleaned() {
    let t = TempDir::new("tmp");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"aaa").unwrap();
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::None).unwrap();
    backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();

    // What a crash mid-write leaves: temp files, and a chunk with no snapshot.
    fs::create_dir_all(repo_dir.join("chunks/ff")).unwrap();
    fs::write(repo_dir.join("chunks/ff/half-written.tmp"), b"junk").unwrap();
    fs::write(repo_dir.join("snapshots/abc.tmp"), b"junk").unwrap();
    let orphan = btu_core::ChunkId::of(b"orphan");
    repo.put_chunk(orphan, b"orphan").unwrap();

    let mut repo = Repo::open(&repo_dir).unwrap();
    let (_, _, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(s.stray_temp_files, 2);
    assert!(!repo_dir.join("chunks/ff/half-written.tmp").exists());

    let r = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(r.ok());
    assert_eq!(r.unreferenced, 1);
    let p = forget::prune(&mut repo, false, &mut |_, _| {}).unwrap();
    assert_eq!(p.chunks_removed, 1);
    let r = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(r.ok());
    assert_eq!(r.unreferenced, 0);

    let log = fs::read_dir(repo_dir.join("logs")).unwrap().count();
    assert_eq!(log, 1, "a log file is written");
}

#[test]
fn forget_and_prune_reclaim_space() {
    let t = TempDir::new("forget");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::None).unwrap();
    // Three backups, each with a different file.
    for i in 0..3 {
        let _ = fs::remove_file(src.join(format!("v{}.txt", i.max(1) - 1)));
        fs::write(src.join(format!("v{i}.txt")), format!("version {i}")).unwrap();
        backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    }
    assert_eq!(repo.snapshots().unwrap().len(), 3);
    assert!(forget::forget(&mut repo, &Policy::default(), false).is_err());

    let keep1 = Policy {
        last: 1,
        ..Default::default()
    };
    let dry = forget::forget(&mut repo, &keep1, true).unwrap();
    assert_eq!(dry.forgotten, 0);
    assert_eq!(dry.decisions.iter().filter(|d| !d.keep()).count(), 2);
    assert_eq!(
        repo.snapshots().unwrap().len(),
        3,
        "dry run changes nothing"
    );

    let r = forget::forget(&mut repo, &keep1, false).unwrap();
    assert_eq!(r.forgotten, 2);
    let p = forget::prune(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(p.chunks_removed >= 1);
    let p = forget::prune(&mut repo, false, &mut |_, _| {}).unwrap();
    assert!(p.chunks_removed >= 1);
    assert!(p.bytes_freed > 0);

    let r = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(r.ok(), "{r:?}");
    assert_eq!(r.unreferenced, 0);
    assert_eq!(r.snapshots, 1);
}

#[test]
fn test_restore_and_repair() {
    let t = TempDir::new("testrestore");
    let src = t.0.join("src");
    fs::create_dir_all(src.join("d")).unwrap();
    for i in 0..10 {
        fs::write(
            src.join(format!("d/f{i}.txt")),
            format!("file {i} ").repeat(100),
        )
        .unwrap();
    }
    fs::write(src.join("ro.txt"), b"read only").unwrap();
    let mut perm = fs::metadata(src.join("ro.txt")).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(src.join("ro.txt"), perm.clone()).unwrap();

    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::Fast).unwrap();
    let (_, snap, _) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();

    // In memory, a sample.
    let r =
        testrestore::test_restore(&repo, &snap, Some(4), None, false, &mut |_, _, _| {}).unwrap();
    assert!(r.ok(), "{:?}", r.failures);
    assert_eq!((r.checked, r.identical), (4, 4));

    // Everything, written to a scratch folder that is removed afterwards.
    let scratch = t.0.join("scratch");
    let r = testrestore::test_restore(&repo, &snap, None, Some(&scratch), false, &mut |_, _, _| {})
        .unwrap();
    assert!(r.ok(), "{:?}", r.failures);
    assert_eq!(r.identical, 11);
    assert!(!scratch.exists(), "scratch folder cleaned up");

    // Change one original, delete another: not failures.
    fs::write(src.join("d/f0.txt"), b"edited").unwrap();
    fs::remove_file(src.join("d/f1.txt")).unwrap();
    let r = testrestore::test_restore(&repo, &snap, None, None, false, &mut |_, _, _| {}).unwrap();
    assert!(r.ok());
    assert_eq!((r.identical, r.changed_since, r.original_gone), (9, 1, 1));

    // Damage the chunk of an unchanged file: test restore fails, repair
    // removes it, and the next backup stores it again.
    let victim = snap
        .entries
        .iter()
        .find(|e| e.path == "d/f5.txt")
        .unwrap()
        .chunks[0];
    let hex = victim.to_hex();
    let cf = repo_dir.join("chunks").join(&hex[..2]).join(&hex);
    let mut b = fs::read(&cf).unwrap();
    let last = b.len() - 1;
    b[last] ^= 0xff;
    fs::write(&cf, b).unwrap();
    let r = testrestore::test_restore(&repo, &snap, None, None, false, &mut |_, _, _| {}).unwrap();
    assert_eq!(r.failures.len(), 1, "{:?}", r.failures);

    let mut repo = Repo::open(&repo_dir).unwrap();
    let v = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert_eq!(v.damaged.len(), 1);
    assert_eq!(verify::remove_damaged(&mut repo, &v).unwrap(), 1);
    let v = verify::verify(&mut repo, false, &mut |_, _| {}).unwrap();
    assert_eq!(v.missing, vec![victim]);

    let mut repo = Repo::open(&repo_dir).unwrap();
    backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    let v = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(v.ok(), "{v:?}");

    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    let _ = fs::set_permissions(src.join("ro.txt"), perm);
}

#[test]
fn a_failed_chunk_write_fails_the_backup() {
    use btu_core::snapshot::ChunkId;
    let t = TempDir::new("writefail");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    // Many small files (one chunk each); the last one's chunk can't be
    // written. Written in the background, the error may surface while a
    // later file is stored, or only at the end: either way the backup must
    // fail rather than save a snapshot naming a chunk that isn't there.
    for i in 0..40 {
        fs::write(src.join(format!("f{i:02}.txt")), format!("file {i}")).unwrap();
    }
    let doomed = ChunkId::of(b"file 39").to_hex();
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::Max).unwrap();
    // A file where the chunk's folder should be.
    fs::write(repo_dir.join("chunks").join(&doomed[..2]), b"in the way").unwrap();

    let r = backup::backup(&mut repo, &src, &Ignore::new(), &mut none);
    assert!(r.is_err(), "backup should fail");
    assert!(repo.snapshots().unwrap().is_empty(), "no snapshot saved");

    // With the obstacle gone, the same repo object backs up fine.
    fs::remove_file(repo_dir.join("chunks").join(&doomed[..2])).unwrap();
    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(snap.files, 40);
    assert!(s.bytes_stored > 0);
    assert!(verify::verify(&mut repo, true, &mut |_, _| {}).unwrap().ok());

    // Queued chunks are deduplicated, and a snapshot can't be saved until
    // they are flushed.
    let data = b"queued".to_vec();
    let id = ChunkId::of(&data);
    assert!(repo.queue_chunk(id, data.clone()).unwrap());
    assert!(!repo.queue_chunk(id, data).unwrap(), "already queued");
    assert!(repo.save_snapshot(&snap).is_err());
    assert!(repo.flush().unwrap() > 0);
    assert_eq!(repo.get_chunk(&id).unwrap(), b"queued");
    repo.save_snapshot(&snap).unwrap();
}

#[test]
fn lost_chunks_of_unchanged_files_are_stored_again_and_reported() {
    let t = TempDir::new("restored");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"aaa").unwrap();
    fs::write(src.join("b.txt"), b"bbb").unwrap();
    // Old enough that the backup trusts size and time and skips them.
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for f in ["a.txt", "b.txt"] {
        let f = fs::File::options().write(true).open(src.join(f)).unwrap();
        f.set_modified(hour_ago).unwrap();
    }
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::None).unwrap();
    let (_, first, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(s.restored_files, 0);
    assert!(first.restored.is_empty());

    // The destination loses a.txt's only chunk.
    let a = first.entries.iter().find(|e| e.path == "a.txt").unwrap();
    assert_eq!(a.chunks.len(), 1);
    let lost = a.chunks[0];
    let mut repo = Repo::open(&repo_dir).unwrap();
    repo.delete_chunk(&lost).unwrap();
    assert!(!verify::verify(&mut repo, false, &mut |_, _| {}).unwrap().ok());

    // a.txt is unchanged but is read again, and the backup says so.
    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(s.restored_files, 1);
    assert_eq!(s.unchanged_files, 1, "b.txt is still skipped");
    assert_eq!(snap.restored, vec!["a.txt".to_string()]);
    let log: String = fs::read_dir(repo_dir.join("logs"))
        .unwrap()
        .map(|f| fs::read_to_string(f.unwrap().path()).unwrap())
        .collect();
    assert!(log.contains("stored again: a.txt"), "{log}");

    // The same content makes the same chunk, so the first snapshot is whole
    // again too.
    let r = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(r.ok(), "{r:?}");

    // Nothing lost: nothing to report.
    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(s.restored_files, 0);
    assert!(snap.restored.is_empty());
}

#[test]
fn lost_chunks_of_just_modified_files_are_reported_too() {
    // Files changed in the last few seconds are always read again; losing
    // their stored data must still be noticed.
    let t = TempDir::new("restored-racy");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("new.txt"), b"just written").unwrap();
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::None).unwrap();
    let (_, first, _) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    let lost = first.entries.iter().find(|e| e.path == "new.txt").unwrap().chunks[0];
    repo.delete_chunk(&lost).unwrap();

    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(s.unchanged_files, 0, "too new to skip");
    assert_eq!(s.restored_files, 1);
    assert_eq!(snap.restored, vec!["new.txt".to_string()]);
    assert!(verify::verify(&mut repo, true, &mut |_, _| {}).unwrap().ok());

    // A file whose old data was lost but whose content changed can't bring
    // it back: nothing was stored again, so nothing is claimed. (The old
    // snapshot stays incomplete, which verify reports.)
    let (_, latest, _) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    let c = latest.entries.iter().find(|e| e.path == "new.txt").unwrap().chunks[0];
    repo.delete_chunk(&c).unwrap();
    fs::write(src.join("new.txt"), b"different now").unwrap();
    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert_eq!(s.restored_files, 0);
    assert!(snap.restored.is_empty());
    assert!(!verify::verify(&mut repo, false, &mut |_, _| {}).unwrap().ok());
}

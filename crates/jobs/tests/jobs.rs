//! Mirror and sync behaviour on real folders, and running a saved job.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use btu_core::Ignore;
use btu_jobs::{
    Conflict, Job, Kind, Retention, Schedule, SkipList, Store, folders, mirror, runner, sync,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("btu-j-{tag}-{}", std::process::id()));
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

fn write(p: &Path, data: &str) {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(p, data).unwrap();
}

/// Write, then push the modified time `secs` into the future, so "newer"
/// is unambiguous even on fast machines.
fn write_later(p: &Path, data: &str, secs: u64) {
    write(p, data);
    let f = fs::File::options().write(true).open(p).unwrap();
    f.set_modified(SystemTime::now() + Duration::from_secs(secs))
        .unwrap();
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap()
}

fn listing(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel.starts_with(".btu-") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
                out.push(format!("{rel}/"));
            } else {
                out.push(format!("{rel}={}", read(&p)));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn mirror_makes_an_exact_copy() {
    let t = TempDir::new("mirror");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("a.txt"), "a1");
    write(&src.join("sub/b.txt"), "b1");
    write(&src.join("skip.tmp"), "tmp");
    fs::create_dir_all(src.join("emptydir")).unwrap();
    let mut ig = Ignore::new();
    ig.add("*.tmp").unwrap();

    let s = mirror::mirror(&src, &dst, &ig, true, false, &mut |_, _| {}).unwrap();
    assert_eq!((s.copied, s.updated, s.deleted), (2, 0, 0));
    assert_eq!(
        listing(&dst),
        vec!["a.txt=a1", "emptydir/", "sub/", "sub/b.txt=b1"]
    );

    // Nothing changed: nothing copied.
    let s = mirror::mirror(&src, &dst, &ig, true, false, &mut |_, _| {}).unwrap();
    assert_eq!((s.copied, s.updated, s.deleted, s.unchanged), (0, 0, 0, 2));

    // Edit, delete, add; extra file in the destination; ignored file there.
    write_later(&src.join("a.txt"), "a2", 5);
    fs::remove_dir_all(src.join("sub")).unwrap();
    write(&src.join("new.txt"), "n");
    write(&dst.join("stray.txt"), "s");
    write(&dst.join("local.tmp"), "kept: ignored files are left alone");
    let dry = mirror::mirror(&src, &dst, &ig, true, true, &mut |_, _| {}).unwrap();
    assert_eq!((dry.copied, dry.updated, dry.deleted), (1, 1, 2));
    assert!(dst.join("stray.txt").exists(), "dry run changes nothing");

    let s = mirror::mirror(&src, &dst, &ig, true, false, &mut |_, _| {}).unwrap();
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!((s.copied, s.updated, s.deleted), (1, 1, 2));
    assert_eq!(
        listing(&dst),
        vec![
            "a.txt=a2",
            "emptydir/",
            "local.tmp=kept: ignored files are left alone",
            "new.txt=n"
        ]
    );
    // The old a.txt and the deleted files were kept.
    let trash = s.trash.unwrap();
    assert_eq!(read(&trash.join("a.txt")), "a1");
    assert_eq!(read(&trash.join("sub/b.txt")), "b1");
    assert_eq!(read(&trash.join("stray.txt")), "s");

    // Refuses dangerous pairs.
    assert!(mirror::mirror(&src, &src.join("x"), &ig, true, false, &mut |_, _| {}).is_err());
}

#[test]
fn sync_carries_changes_both_ways() {
    let t = TempDir::new("sync");
    let (a, b) = (t.0.join("a"), t.0.join("b"));
    let state = t.0.join("state.json");
    let ig = Ignore::new();
    let run = || sync::sync(&a, &b, &ig, true, &state, &mut |_| {}).unwrap();

    // First sync merges, never deletes.
    write(&a.join("only-a.txt"), "A");
    write(&b.join("only-b.txt"), "B");
    write(&a.join("same.txt"), "same");
    write(&b.join("same.txt"), "same");
    fs::create_dir_all(b.join("dir-b")).unwrap();
    let s = run();
    assert!(s.first_sync);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!(listing(&a), listing(&b));
    assert_eq!(listing(&a).len(), 4);

    // Steady state.
    let s = run();
    assert_eq!((s.a_to_b, s.b_to_a, s.conflicts), (0, 0, 0));

    // Edit in A, delete in B, add in B.
    write_later(&a.join("same.txt"), "edited in A", 5);
    fs::remove_file(b.join("only-a.txt")).unwrap();
    write(&b.join("sub/new.txt"), "new in B");
    let s = run();
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!((s.a_to_b, s.b_to_a, s.deleted_in_a), (1, 1, 1));
    assert_eq!(read(&b.join("same.txt")), "edited in A");
    assert!(!a.join("only-a.txt").exists());
    assert_eq!(read(&a.join("sub/new.txt")), "new in B");
    assert_eq!(listing(&a), listing(&b));

    // Both sides edit the same file: newer wins, the other is kept.
    write_later(&a.join("only-b.txt"), "A's edit", 10);
    write_later(&b.join("only-b.txt"), "B's newer edit", 20);
    let s = run();
    assert_eq!(s.conflicts, 1);
    assert_eq!(read(&a.join("only-b.txt")), "B's newer edit");
    let conflict: Vec<_> = fs::read_dir(&a)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("(conflict"))
        .collect();
    assert_eq!(conflict.len(), 1, "{conflict:?}");
    assert_eq!(read(&a.join(&conflict[0])), "A's edit");
    // The conflict copy reaches B on the next run.
    run();
    assert_eq!(listing(&a), listing(&b));

    // Delete on one side, edit on the other: the edit wins.
    fs::remove_file(a.join("same.txt")).unwrap();
    write_later(&b.join("same.txt"), "edited in B", 30);
    run();
    assert_eq!(read(&a.join("same.txt")), "edited in B");

    // Deleting a folder deletes it on the other side.
    fs::remove_dir_all(b.join("sub")).unwrap();
    run();
    assert!(!a.join("sub").exists());
    assert_eq!(listing(&a), listing(&b));

    // A side that suddenly looks empty is refused.
    for e in fs::read_dir(&b).unwrap() {
        let p = e.unwrap().path();
        if p.file_name().unwrap().to_string_lossy().starts_with(".btu") {
            continue;
        }
        if p.is_dir() {
            fs::remove_dir_all(p).unwrap();
        } else {
            fs::remove_file(p).unwrap();
        }
    }
    assert!(sync::sync(&a, &b, &ig, true, &state, &mut |_| {}).is_err());
    assert!(a.join("same.txt").exists(), "A untouched");
}

/// Rewrite at the same size and put the old modified time back: what a
/// second write within one clock tick of the first looks like.
fn rewrite_same_tick(p: &Path, data: &str) {
    let mtime = fs::metadata(p).unwrap().modified().unwrap();
    assert_eq!(fs::metadata(p).unwrap().len(), data.len() as u64);
    write(p, data);
    let f = fs::File::options().write(true).open(p).unwrap();
    f.set_modified(mtime).unwrap();
}

fn age(p: &Path) {
    let f = fs::File::options().write(true).open(p).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
}

#[test]
fn mirror_catches_a_same_tick_rewrite() {
    let t = TempDir::new("mirror-racy");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("doc.txt"), "v0");
    write(&src.join("old.txt"), "stable");
    age(&src.join("old.txt"));
    let ig = Ignore::new();
    mirror::mirror(&src, &dst, &ig, true, false, &mut |_, _| {}).unwrap();

    rewrite_same_tick(&src.join("doc.txt"), "v1");
    let s = mirror::mirror(&src, &dst, &ig, true, false, &mut |_, _| {}).unwrap();
    assert_eq!(read(&dst.join("doc.txt")), "v1", "{}", s.summary());
    assert_eq!((s.updated, s.unchanged), (1, 1), "{}", s.summary());

    // Unchanged since: compared, found equal, not copied again.
    let s = mirror::mirror(&src, &dst, &ig, true, false, &mut |_, _| {}).unwrap();
    assert_eq!((s.updated, s.unchanged), (0, 2), "{}", s.summary());
}

#[test]
fn sync_catches_a_same_tick_rewrite() {
    let t = TempDir::new("sync-racy");
    let (a, b) = (t.0.join("a"), t.0.join("b"));
    let state = t.0.join("state.json");
    write(&a.join("doc.txt"), "v0");
    write(&b.join("other.txt"), "x");
    let ig = Ignore::new();
    let run = || sync::sync(&a, &b, &ig, true, &state, &mut |_| {}).unwrap();
    run();
    assert_eq!(read(&b.join("doc.txt")), "v0");

    // Changed in A only, keeping the time B's copy was given.
    rewrite_same_tick(&a.join("doc.txt"), "v1");
    let s = run();
    assert_eq!(read(&b.join("doc.txt")), "v1", "{}", s.summary());
    assert_eq!((s.a_to_b, s.b_to_a, s.conflicts), (1, 0, 0), "{}", s.summary());
    assert_eq!(listing(&a), listing(&b), "no conflict copies");

    // And the same from B's side.
    rewrite_same_tick(&b.join("doc.txt"), "v2");
    let s = run();
    assert_eq!(read(&a.join("doc.txt")), "v2", "{}", s.summary());
    assert_eq!((s.a_to_b, s.b_to_a, s.conflicts), (0, 1, 0), "{}", s.summary());

    let s = run();
    assert_eq!((s.a_to_b, s.b_to_a, s.conflicts), (0, 0, 0), "{}", s.summary());
}

#[test]
fn skipped_paths_and_types_are_left_out() {
    let t = TempDir::new("skip");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let (a, b) = (t.0.join("a"), t.0.join("b"));
    for f in ["keep.txt", "big.ISO", "cache/x.bin", "docs/old/1.txt", "docs/new.txt"] {
        write(&a.join(f), "a");
        write(&b.join(f), "b");
    }
    write(&a.join("disk.iso/inside.txt"), "a"); // a folder, not a file type
    let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let job = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: "two".into(),
        kind: Kind::Versioned,
        sources: vec![s(&a), s(&b)],
        destination: s(&t.0.join("repo")),
        // Skips are per source: a's cache, b's docs\old.
        skip: vec![s(&a.join("cache")), s(&b.join("docs").join("old"))],
        skip_types: vec!["iso".into()],
        exclude: Vec::new(),
        max_size: None,
        schedule: Schedule::Manual,
        watch: false,
        retention: Retention::default(),
        keep_deleted: true,
        test_restore: 0,
        verify: false,
        compare_source: false,
        full_verify_days: 0,
        compression: None,
        full_every: 0,
        image_all_sectors: false,
        split_files: false,
        piece_mb: 0,
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
        hyperv: false,
        git_loose: true,
        undo_days: 0,
        conflict: Conflict::KeepBoth,
        check_copies: false,
    };
    job.validate().unwrap();
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let repo = btu_core::Repo::open(&t.0.join("repo")).unwrap();
    let paths = |src: &std::path::Path| -> Vec<String> {
        let snaps = repo.snapshots().unwrap();
        let (_, snap) = snaps
            .iter()
            .find(|(_, x)| x.source.eq_ignore_ascii_case(&s(src)))
            .unwrap();
        let mut v: Vec<String> = snap.entries.iter().map(|e| e.path.clone()).collect();
        v.sort();
        v
    };
    assert_eq!(
        paths(&a),
        ["disk.iso", "disk.iso/inside.txt", "docs", "docs/new.txt", "docs/old", "docs/old/1.txt", "keep.txt"]
    );
    assert_eq!(paths(&b), ["cache", "cache/x.bin", "docs", "docs/new.txt", "keep.txt"]);

    // Overlapping sources are refused.
    let mut bad = job.clone();
    bad.sources.push(s(&a.join("docs")));
    assert!(bad.validate().unwrap_err().contains("inside the source"));
}

#[test]
fn saved_jobs_run_and_record_history() {
    let t = TempDir::new("runner");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let src = t.0.join("src");
    write(&src.join("doc.txt"), "hello");
    let job = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: "docs".into(),
        kind: Kind::Versioned,
        sources: vec![src.to_string_lossy().into_owned()],
        destination: t.0.join("repo").to_string_lossy().into_owned(),
        skip: Vec::new(),
        skip_types: Vec::new(),
        exclude: vec!["*.tmp".into()],
        max_size: None,
        schedule: Schedule::Every {
            minutes: 60,
            days: Vec::new(),
            window: None,
        },
        watch: false,
        retention: Retention {
            last: 2,
            ..Default::default()
        },
        keep_deleted: true,
        test_restore: 5,
        verify: false,
        compare_source: false,
        full_verify_days: 0,
        compression: None,
        full_every: 0,
        image_all_sectors: false,
        split_files: false,
        piece_mb: 0,
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
        hyperv: false,
        git_loose: true,
        undo_days: 0,
        conflict: Conflict::KeepBoth,
        check_copies: false,
    };
    job.validate().unwrap();
    let mut cfg = store.load().unwrap();
    cfg.jobs.push(job.clone());
    store.save(&cfg).unwrap();

    assert_eq!(runner::due_jobs(&store).unwrap().len(), 1, "never run: due");
    for i in 0..3 {
        write(&src.join("doc.txt"), &format!("v{i}"));
        let rec = runner::run_job(&store, &job, &mut |_| {});
        assert!(rec.ok, "{}", rec.summary);
    }
    assert!(runner::due_jobs(&store).unwrap().is_empty(), "just ran");
    let st = store.load_state();
    assert!(st.last_ok.contains_key("docs"));
    let repo = btu_core::Repo::open(&t.0.join("repo")).unwrap();
    assert_eq!(repo.snapshots().unwrap().len(), 2, "retention keeps 2");

    // A failing job is recorded as failed.
    let mut bad = job.clone();
    bad.name = "bad".into();
    bad.sources = vec![t.0.join("missing").to_string_lossy().into_owned()];
    let rec = runner::run_job(&store, &bad, &mut |_| {});
    assert!(!rec.ok);
    let st = store.load_state();
    assert!(!st.last["bad"].ok);
    assert!(!st.last_ok.contains_key("bad"));

    // A mirror job.
    let m = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: "mirror".into(),
        kind: Kind::Mirror,
        destination: t.0.join("copy").to_string_lossy().into_owned(),
        retention: Retention::default(),
        test_restore: 0,
        ..job
    };
    let rec = runner::run_job(&store, &m, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert_eq!(read(&t.0.join("copy/doc.txt")), "v2");
}

#[test]
fn the_shared_skip_list_applies_to_jobs_that_use_it() {
    let t = TempDir::new("shared-skip");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let src = t.0.join("src");
    for f in [
        "keep.txt",
        "disc.iso",
        "app/node_modules/m.js",
        "cache/c.bin",
        "sub/cache/kept.bin",
        "big.bin",
    ] {
        write(&src.join(f), if f == "big.bin" { "0123456789" } else { "x" });
    }
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut cfg = store.load().unwrap();
    cfg.skip = SkipList {
        types: vec!["iso".into()],
        exclude: vec!["node_modules/".into()],
        // One path in this job's source, one elsewhere.
        paths: vec![s(&src.join("cache")), s(&t.0.join("elsewhere"))],
        max_size: Some(5),
    };
    store.save(&cfg).unwrap();

    let job = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: "v".into(),
        kind: Kind::Versioned,
        sources: vec![s(&src)],
        destination: s(&t.0.join("repo")),
        skip: Vec::new(),
        skip_types: Vec::new(),
        exclude: Vec::new(),
        max_size: None,
        schedule: Schedule::Manual,
        watch: false,
        retention: Retention::default(),
        keep_deleted: true,
        test_restore: 0,
        verify: false,
        compare_source: false,
        full_verify_days: 0,
        compression: None,
        full_every: 0,
        image_all_sectors: false,
        split_files: false,
        piece_mb: 0,
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
        hyperv: false,
        git_loose: true,
        undo_days: 0,
        conflict: Conflict::KeepBoth,
        check_copies: false,
    };
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let repo = btu_core::Repo::open(&t.0.join("repo")).unwrap();
    let snaps = repo.snapshots().unwrap();
    let mut paths: Vec<String> = snaps[0].1.entries.iter().map(|e| e.path.clone()).collect();
    paths.sort();
    assert_eq!(
        paths,
        ["app", "keep.txt", "sub", "sub/cache", "sub/cache/kept.bin"]
    );

    // A mirror job that turns the shared list off copies everything.
    let all = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: "m".into(),
        kind: Kind::Mirror,
        destination: s(&t.0.join("copy")),
        shared_skip: false,
        hyperv: false,
        git_loose: true,
        ..job.clone()
    };
    let rec = runner::run_job(&store, &all, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let copy = listing(&t.0.join("copy"));
    assert_eq!(copy.len(), 11, "{copy:?}");
    assert!(copy.contains(&"disc.iso=x".to_string()));

    // ...and with it on, the mirror leaves the same things out.
    let some = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: "m2".into(),
        kind: Kind::Mirror,
        destination: s(&t.0.join("copy2")),
        ..job.clone()
    };
    let rec = runner::run_job(&store, &some, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert_eq!(
        listing(&t.0.join("copy2")),
        ["app/", "keep.txt=x", "sub/", "sub/cache/", "sub/cache/kept.bin=x"]
    );

    // A shared list that can't be read fails the run.
    let mut cfg = store.load().unwrap();
    cfg.skip.exclude = vec!["/".into()];
    store.save(&cfg).unwrap();
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(!rec.ok);
    std::fs::write(&store.config_path, "{ not json").unwrap();
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(!rec.ok, "an unreadable config fails the run");
}

/// A stored chunk: its id and where its bytes are (packs hold many).
#[derive(Debug, Clone, PartialEq)]
struct StoredChunk {
    id: String,
    file: PathBuf,
    offset: u64,
    len: u64,
}

impl StoredChunk {
    /// Flip the byte in the middle of the stored chunk.
    fn damage(&self) {
        let mut b = fs::read(&self.file).unwrap();
        b[(self.offset + self.len / 2) as usize] ^= 0xFF;
        fs::write(&self.file, b).unwrap();
    }

    fn remove(&self, repo: &Path) {
        let mut r = btu_core::Repo::open(repo).unwrap();
        r.delete_chunk(&btu_core::snapshot::ChunkId::from_hex(&self.id).unwrap()).unwrap();
    }
}

/// Every chunk stored in a repository, by id.
fn chunk_files(repo: &Path) -> Vec<StoredChunk> {
    let mut r = btu_core::Repo::open(repo).unwrap();
    let mut out: Vec<StoredChunk> = r
        .chunk_ids()
        .unwrap()
        .iter()
        .map(|id| {
            let (file, offset, len) = r.chunk_location(id).unwrap();
            StoredChunk { id: id.to_hex(), file, offset, len }
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn verify_job(t: &TempDir, name: &str, verify: bool, full_days: u32) -> Job {
    let src = t.0.join("src");
    for i in 0..5 {
        let f = src.join(format!("f{i}.txt"));
        write(&f, &format!("file {i} ").repeat(1000));
        // Old enough that later backups skip them as unchanged.
        age(&f);
    }
    let job = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: name.into(),
        kind: Kind::Versioned,
        sources: vec![src.to_string_lossy().into_owned()],
        destination: t.0.join(name).to_string_lossy().into_owned(),
        skip: Vec::new(),
        skip_types: Vec::new(),
        exclude: Vec::new(),
        max_size: None,
        schedule: Schedule::Manual,
        watch: false,
        retention: Retention::default(),
        keep_deleted: true,
        test_restore: 0,
        verify,
        compare_source: false,
        full_verify_days: full_days,
        compression: None,
        full_every: 0,
        image_all_sectors: false,
        split_files: false,
        piece_mb: 0,
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
        hyperv: false,
        git_loose: true,
        undo_days: 0,
        conflict: Conflict::KeepBoth,
        check_copies: false,
    };
    job.validate().unwrap();
    job
}

#[test]
fn quick_verify_after_each_run_finds_missing_data() {
    let t = TempDir::new("verify-quick");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let job = verify_job(&t, "quick", true, 0);

    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(rec.summary.contains("quick check OK"), "{}", rec.summary);
    assert!(!rec.summary.contains("full check"), "{}", rec.summary);
    assert!(store.load_state().last_full_verify.is_empty(), "quick only");

    // Lose every chunk, and one of the files. The backup stores the four
    // files it still has again, but the first snapshot's copy of f0 is gone
    // for good, and only the verify notices.
    for c in chunk_files(Path::new(&job.destination)) {
        c.remove(Path::new(&job.destination));
    }
    fs::remove_file(t.0.join("src/f0.txt")).unwrap();
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(!rec.ok, "a missing chunk fails the run: {}", rec.summary);
    assert!(rec.summary.contains("quick check FAILED: 1 chunks missing"), "{}", rec.summary);
    assert!(rec.summary.contains("--full"), "says what to run: {}", rec.summary);
    assert!(rec.summary.contains("lost the data of 4 files"), "{}", rec.summary);
    let st = store.load_state();
    assert!(!st.last["quick"].ok);
    assert!(st.last_ok.contains_key("quick"), "the first run still counts");

    // Without verify the same repository runs "ok": the check is what saw it.
    let off = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        verify: false,
        compare_source: false,
        ..job
    };
    let rec = runner::run_job(&store, &off, &mut |_| {});
    assert!(rec.ok && !rec.summary.contains("check OK"), "{}", rec.summary);
}

#[test]
fn a_job_warns_when_the_destination_lost_data() {
    let t = TempDir::new("restored");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let job = verify_job(&t, "lossy", true, 0);
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok && rec.warnings == 0, "{}", rec.summary);

    // Lose one chunk while every source file is still there and unchanged.
    let chunks = chunk_files(Path::new(&job.destination));
    chunks[0].remove(Path::new(&job.destination));
    let rec = runner::run_job(&store, &job, &mut |_| {});
    // Stored again, so the backup is complete and the verify passes, but
    // the run says the destination lost data, first thing.
    assert!(rec.ok, "{}", rec.summary);
    assert_eq!(rec.warnings, 1, "{}", rec.summary);
    assert!(
        rec.summary.starts_with("WARNING: ")
            && rec.summary.contains("the destination had lost the data of 1 file, stored again: f"),
        "{}",
        rec.summary
    );
    assert!(rec.summary.contains("quick check OK"), "{}", rec.summary);

    // Nothing lost since: no warning.
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok && rec.warnings == 0 && !rec.summary.contains("WARNING"), "{}", rec.summary);
}

#[test]
fn full_verify_runs_when_due_and_finds_damage() {
    let t = TempDir::new("verify-full");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let job = verify_job(&t, "full", false, 7);

    // Never checked: due on the first run.
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(rec.summary.contains("full check OK ("), "{}", rec.summary);
    let first = store.load_state().last_full_verify["full"];
    assert!(first > 0);

    // Damage a chunk. Not due again yet, and a quick check (off here
    // anyway) can't see damage, so the run passes.
    let chunks = chunk_files(Path::new(&job.destination));
    chunks[0].damage();
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(!rec.summary.contains("full check"), "not due: {}", rec.summary);
    assert_eq!(store.load_state().last_full_verify["full"], first);

    // Eight days later it is due, re-reads everything and fails.
    store.record_full_verify("full", first - 8 * 86_400).unwrap();
    let mut lines = Vec::new();
    let rec = runner::run_job(&store, &job, &mut |l| lines.push(l.to_string()));
    assert!(!rec.ok, "{}", rec.summary);
    assert!(rec.summary.contains("full check FAILED: 1 chunks damaged"), "{}", rec.summary);
    assert!(lines.iter().any(|l| l == "full check: re-reading every stored chunk of every snapshot"), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("full check: re-reading, ") && l.contains(" blocks (")), "{lines:?}");
    // A failed check isn't recorded, so the next run checks again.
    assert_eq!(store.load_state().last_full_verify["full"], first - 8 * 86_400);
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(!rec.ok && rec.summary.contains("chunks damaged"), "{}", rec.summary);

    // Repaired (the damaged chunk removed) and the file changed so the
    // backup stores it again: the full check passes and is recorded.
    chunks[0].remove(Path::new(&job.destination));
    for i in 0..5 {
        write(&t.0.join("src").join(format!("f{i}.txt")), &format!("new {i} ").repeat(1000));
    }
    // The old snapshots still need the removed chunk; forget them so only
    // the new one is checked.
    let keep_new = Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        retention: Retention {
            last: 1,
            ..Default::default()
        },
        ..job.clone()
    };
    let rec = runner::run_job(&store, &keep_new, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(rec.summary.contains("full check OK"), "{}", rec.summary);
    assert!(store.load_state().last_full_verify["full"] > first - 8 * 86_400);
}

#[test]
fn full_verify_due_follows_the_interval() {
    let t = TempDir::new("verify-due");
    let mut job = verify_job(&t, "due", false, 3);
    let mut st = btu_jobs::State::default();
    let now = 1_000_000_000;
    assert!(runner::full_verify_due(&job, &st, now), "never checked");
    st.last_full_verify.insert("due".into(), now - 3 * 86_400 + 1);
    assert!(!runner::full_verify_due(&job, &st, now), "a second early");
    st.last_full_verify.insert("due".into(), now - 3 * 86_400);
    assert!(runner::full_verify_due(&job, &st, now), "exactly 3 days");
    st.last_full_verify.insert("due".into(), now + 500);
    assert!(!runner::full_verify_due(&job, &st, now), "clock went back");
    job.full_verify_days = 0;
    st.last_full_verify.clear();
    assert!(!runner::full_verify_due(&job, &st, now), "0: never");
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn plain_job(name: &str, kind: Kind, sources: &[&Path], dest: &Path) -> Job {
    Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: name.into(),
        kind,
        sources: sources.iter().map(|p| s(p)).collect(),
        destination: s(dest),
        skip: Vec::new(),
        skip_types: Vec::new(),
        exclude: Vec::new(),
        max_size: None,
        schedule: Schedule::Manual,
        watch: false,
        retention: Retention::default(),
        keep_deleted: true,
        test_restore: 0,
        verify: false,
        compare_source: false,
        full_verify_days: 0,
        compression: None,
        full_every: 0,
        image_all_sectors: false,
        split_files: false,
        piece_mb: 0,
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
        hyperv: false,
        git_loose: true,
        undo_days: 0,
        conflict: Conflict::KeepBoth,
        check_copies: false,
    }
}

/// (volume serial, file index): equal for two hard links to one file.
fn file_id(p: &Path) -> (u32, u64) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let f = fs::File::open(p).unwrap();
    // SAFETY: plain data, zero is valid; the handle is open for the call.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    assert!(unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) } != 0);
    (
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    )
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn folders_keep_plain_readable_versions() {
    let t = TempDir::new("folders");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let (docs, pics, dest) = (t.0.join("src/docs"), t.0.join("other/pics"), t.0.join("dest"));
    write(&docs.join("a.txt"), "a1");
    write(&docs.join("sub/b.txt"), "b1");
    write(&docs.join("skip.tmp"), "tmp");
    write(&pics.join("p.txt"), "p1");
    let mut job = plain_job("f", Kind::Folders, &[&docs, &pics], &dest);
    job.exclude = vec!["*.tmp".into()];
    job.check_copies = true;
    job.validate().unwrap();

    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(
        rec.summary.contains("3 copied") && rec.summary.contains("3 copies checked"),
        "{}",
        rec.summary
    );
    let v = folders::list(&dest, "f");
    assert_eq!(v.len(), 1);
    // Laid out by full path, under the drive letter.
    let (ld, lp) = (folders::layout(&docs).unwrap(), folders::layout(&pics).unwrap());
    let drive = s(&std::path::absolute(&docs).unwrap())[..1].to_ascii_uppercase();
    assert_eq!(ld.components().next().unwrap().as_os_str().to_string_lossy(), drive);
    let v1 = v[0].path.join(&ld);
    assert_eq!(read(&v1.join("a.txt")), "a1");
    assert_eq!(read(&v1.join("sub/b.txt")), "b1");
    assert!(!v1.join("skip.tmp").exists(), "ignore rules honoured");
    assert_eq!(read(&v[0].path.join(&lp).join("p.txt")), "p1");
    assert!(read(&dest.join("README.txt")).contains("hard links"));
    assert_eq!(names(&dest), [v[0].name.clone(), "README.txt".into()], "no .partial left");
    // "YYYY-MM-DD HHMMSS [job]"
    assert_eq!(v[0].name.len(), 21, "{}", v[0].name);
    assert!(v[0].name.ends_with(" [f]") && !v[0].name.contains(':'));
    assert_eq!(v[0].job.as_deref(), Some("f"));

    // Second run: unchanged files are hard links, changed ones new copies.
    write_later(&docs.join("a.txt"), "a2", 5);
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(rec.summary.contains("1 copied, 2 unchanged (hard-linked)"), "{}", rec.summary);
    let v = folders::list(&dest, "f");
    assert_eq!(v.len(), 2);
    assert!(v[0].time <= v[1].time);
    let v2 = v[1].path.join(&ld);
    assert_eq!(file_id(&v1.join("sub/b.txt")), file_id(&v2.join("sub/b.txt")));
    assert_eq!(
        file_id(&v[0].path.join(&lp).join("p.txt")),
        file_id(&v[1].path.join(&lp).join("p.txt"))
    );
    assert_ne!(file_id(&v1.join("a.txt")), file_id(&v2.join("a.txt")));
    assert_eq!(read(&v1.join("a.txt")), "a1");
    assert_eq!(read(&v2.join("a.txt")), "a2");

    // A same-size rewrite keeping the old time is still caught.
    rewrite_same_tick(&docs.join("sub/b.txt"), "B1");
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.summary.contains("1 copied, 2 unchanged"), "{}", rec.summary);
    let v = folders::list(&dest, "f");
    assert_eq!(read(&v[2].path.join(&ld).join("sub/b.txt")), "B1");
    assert_eq!(read(&v1.join("sub/b.txt")), "b1", "older versions untouched");

    // Left over: the job's own .partial, one from before folder names
    // carried the job, another job's, an untagged version holding only this
    // job's sources (taken over: no other job uses the destination), and
    // untagged ones holding something else (never touched).
    write(&dest.join("2020-01-01 000000 [f].partial/x.txt"), "half");
    write(&dest.join("2020-01-01 000001.partial/x.txt"), "half");
    write(&dest.join("2020-01-02 000000 [g].partial/x.txt"), "another job's");
    write(&dest.join("2020-01-01 000000").join(&ld).join("a.txt"), "ancient");
    write(&dest.join("2020-01-03 000000/C/elsewhere/x.txt"), "not ours");
    write(&dest.join("2020-01-04 000000").join(&ld).join("a.txt"), "mixed");
    write(&dest.join("2020-01-04 000000/C/elsewhere/x.txt"), "mixed");
    write(&dest.join("not a version/x.txt"), "left alone");
    let all = folders::list_all(&dest);
    assert_eq!(all.len(), 6);
    assert_eq!((all[0].name.as_str(), all[0].job.as_deref()), ("2020-01-01 000000", None));
    assert_eq!(folders::list(&dest, "f").len(), 3);
    let newest_before = folders::list(&dest, "f")[2].name.clone();

    // Retention: keep the last 2. The oldest go; the new one stays.
    job.retention = Retention {
        last: 2,
        ..Default::default()
    };
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(
        rec.summary.contains("1 untagged versions adopted, 3 old versions removed"),
        "{}",
        rec.summary
    );
    let v = folders::list(&dest, "f");
    assert_eq!(v.len(), 2);
    assert_eq!(v[0].name, newest_before);
    assert!(!dest.join("2020-01-01 000000 [f].partial").exists());
    assert!(!dest.join("2020-01-01 000001.partial").exists());
    assert!(!dest.join("2020-01-01 000000").exists(), "adopted, then pruned");
    assert!(dest.join("2020-01-02 000000 [g].partial/x.txt").exists());
    assert!(dest.join("2020-01-03 000000/C/elsewhere/x.txt").exists());
    assert!(dest.join("2020-01-04 000000/C/elsewhere/x.txt").exists());
    assert!(dest.join("not a version/x.txt").exists());
    // The surviving versions still have their (linked) files.
    assert_eq!(read(&v[0].path.join(&ld).join("a.txt")), "a2");
    assert_eq!(read(&v[1].path.join(&lp).join("p.txt")), "p1");

    // A missing source fails the run and leaves no version behind.
    let mut bad = job.clone();
    bad.sources.push(s(&t.0.join("missing")));
    let rec = runner::run_job(&store, &bad, &mut |_| {});
    assert!(!rec.ok);
    assert_eq!(folders::list(&dest, "f").len(), 2);

    // Retention never removes the newest.
    let policy = btu_core::forget::Policy {
        daily: 1,
        ..Default::default()
    };
    let (n, errs) = folders::prune(&dest, "f", &policy);
    assert!(errs.is_empty(), "{errs:?}");
    assert!(n <= 1);
    assert_eq!(folders::list(&dest, "f").last().unwrap().name, v[1].name);
}

#[test]
fn folder_jobs_sharing_a_destination_keep_apart() {
    let t = TempDir::new("folders-shared");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let (src, other, dest) = (t.0.join("src"), t.0.join("other"), t.0.join("dest"));
    write(&src.join("a.txt"), "a1");
    write(&src.join("b.txt"), "b1");
    write(&other.join("o.txt"), "o1");
    let lay = folders::layout(&src).unwrap();
    let lay_o = folders::layout(&other).unwrap();

    // Versions from before folder names carried the job: one of `src`,
    // copied with the files' times so it can be linked against, one of
    // `other`, and a half-written one.
    let legacy = dest.join("2020-01-01 000000");
    fs::create_dir_all(legacy.join(&lay)).unwrap();
    for f in ["a.txt", "b.txt"] {
        fs::copy(src.join(f), legacy.join(&lay).join(f)).unwrap();
    }
    write(&dest.join("2020-01-02 000000").join(&lay_o).join("o.txt"), "o0");
    write(&dest.join("2020-01-03 000000.partial/x.txt"), "half");

    // Two jobs of the same folder (often and kept briefly, rarely and kept
    // long) and one of another folder, all into one destination.
    let mut hourly = plain_job("hourly", Kind::Folders, &[&src], &dest);
    hourly.retention = Retention {
        last: 1,
        ..Default::default()
    };
    let mut daily = plain_job("daily", Kind::Folders, &[&src], &dest);
    daily.retention = Retention {
        last: 5,
        ..Default::default()
    };
    let mut misc = plain_job("misc", Kind::Folders, &[&other], &dest);
    misc.retention = Retention {
        last: 1,
        ..Default::default()
    };
    let mut cfg = store.load().unwrap();
    for j in [&hourly, &daily, &misc] {
        cfg.check_destination(j, None).unwrap();
        cfg.jobs.push(j.clone());
    }
    store.save(&cfg).unwrap();
    let run = |j: &Job| {
        let rec = runner::run_job(&store, j, &mut |_| {});
        assert!(rec.ok, "{}: {}", j.name, rec.summary);
        rec.summary
    };

    // First runs link against the untagged version holding their folder.
    let sum = run(&hourly);
    assert!(sum.contains("0 copied, 2 unchanged (hard-linked)"), "{sum}");
    let h1 = folders::list(&dest, "hourly");
    assert_eq!(h1.len(), 1);
    assert_eq!(
        file_id(&h1[0].path.join(&lay).join("b.txt")),
        file_id(&legacy.join(&lay).join("b.txt"))
    );
    let sum = run(&misc);
    assert!(sum.contains("1 copied, 0 unchanged"), "{sum}");

    // `daily` runs after a change; `hourly` must then compare with its own
    // previous version, not `daily`'s newer one.
    write_later(&src.join("a.txt"), "a2", 5);
    let sum = run(&daily);
    assert!(sum.contains("1 copied, 1 unchanged"), "{sum}");
    let d1 = folders::list(&dest, "daily");
    let sum = run(&hourly);
    assert!(sum.contains("1 copied, 1 unchanged"), "linked to its own version: {sum}");
    let h2 = folders::list(&dest, "hourly");
    assert_eq!(h2.len(), 1, "hourly keeps 1");
    assert_ne!(
        file_id(&h2[0].path.join(&lay).join("a.txt")),
        file_id(&d1[0].path.join(&lay).join("a.txt"))
    );
    // Nothing changed: the next run links everything to its own last one.
    let sum = run(&hourly);
    assert!(sum.contains("0 copied, 2 unchanged"), "{sum}");
    let h3 = folders::list(&dest, "hourly");
    assert_eq!(h3.len(), 1);
    assert_eq!(
        file_id(&h3[0].path.join(&lay).join("a.txt")),
        file_id(&h2[0].path.join(&lay).join("a.txt"))
    );

    // `hourly`'s retention left `daily`'s and `misc`'s only versions, and
    // every untagged one, in place.
    assert_eq!(folders::list(&dest, "daily"), d1);
    assert_eq!(folders::list(&dest, "misc").len(), 1);
    assert!(legacy.join(&lay).join("a.txt").exists());
    assert!(dest.join("2020-01-02 000000").join(&lay_o).join("o.txt").exists());
    assert!(dest.join("2020-01-03 000000.partial/x.txt").exists());
    let untagged = folders::list_all(&dest).iter().filter(|v| v.job.is_none()).count();
    assert_eq!(untagged, 2, "nothing adopted in a shared destination");

    // `daily` keeps 5 of its own; others' versions don't count against it.
    for _ in 0..2 {
        run(&daily);
        run(&misc);
    }
    assert_eq!(folders::list(&dest, "daily").len(), 3);
    assert_eq!(folders::list(&dest, "hourly"), h3);
    assert_eq!(folders::list(&dest, "misc").len(), 1);

    // Restoring: a job's own versions and the untagged ones of its folder.
    let r = folders::restorable(&dest, "hourly", &hourly.sources);
    let names: Vec<&str> = r.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, ["2020-01-01 000000", h3[0].name.as_str()]);
    let r = folders::restorable(&dest, "misc", &misc.sources);
    assert_eq!(r.len(), 2);
    assert!(r[0].job.is_none() && r[1].job.as_deref() == Some("misc"));

    // Renamed: its versions follow it.
    let (n, errs) = folders::retag(&dest, "hourly", "often");
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(n, 1);
    assert!(folders::list(&dest, "hourly").is_empty());
    let o = folders::list(&dest, "often");
    assert_eq!((o.len(), o[0].time), (1, h3[0].time));
    assert!(o[0].name.ends_with(" [often]"));
}

#[test]
fn shared_destinations_that_would_mix_are_refused() {
    let t = TempDir::new("dest-clash");
    let (x, y, d) = (t.0.join("x"), t.0.join("y"), t.0.join("d"));
    let cfg = |jobs: Vec<Job>| btu_jobs::Config {
        jobs,
        ..Default::default()
    };
    let c = cfg(vec![plain_job("fx", Kind::Folders, &[&x], &d)]);
    // Plain-folder jobs share, or nest inside one another.
    for j in [
        plain_job("fy", Kind::Folders, &[&y], &d),
        plain_job("fy", Kind::Folders, &[&x], &d),
        plain_job("fy", Kind::Folders, &[&y], &d.join("in")),
        // Anything inside a plain-folder destination is left alone by it.
        plain_job("m", Kind::Mirror, &[&y], &d.join("m")),
    ] {
        c.check_destination(&j, None).unwrap();
    }
    // A mirror, update or sync owns its whole folder.
    let err = c
        .check_destination(&plain_job("m", Kind::Mirror, &[&y], &d), None)
        .unwrap_err();
    assert!(err.contains("'fx'"), "{err}");
    let mirror = plain_job("m", Kind::Mirror, &[&y], &t.0.join("m"));
    let c = cfg(vec![mirror.clone()]);
    let err = c
        .check_destination(&plain_job("f", Kind::Folders, &[&x], &t.0.join("m/sub")), None)
        .unwrap_err();
    assert!(err.contains("inside"), "{err}");
    let err = c
        .check_destination(&plain_job("u", Kind::Update, &[&x], &t.0), None)
        .unwrap_err();
    assert!(err.contains("inside"), "{err}");
    // Editing a job doesn't clash with itself.
    c.check_destination(&mirror, Some("m")).unwrap();
    // Repository jobs share a repository unless they back up the same folder.
    let repo = t.0.join("repo");
    let c = cfg(vec![plain_job("vx", Kind::Versioned, &[&x], &repo)]);
    c.check_destination(&plain_job("vy", Kind::Versioned, &[&y], &repo), None)
        .unwrap();
    let err = c
        .check_destination(&plain_job("vx2", Kind::Versioned, &[&y, &x], &repo), None)
        .unwrap_err();
    assert!(err.contains("already backs up"), "{err}");
    assert!(
        c.check_destination(&plain_job("f", Kind::Folders, &[&y], &repo), None)
            .is_err()
    );
    // A partition job's folder holds only its backup file.
    let c = cfg(vec![plain_job("sys", Kind::Partition, &[&x], &t.0)]);
    for j in [
        plain_job("f", Kind::Folders, &[&y], &t.0.join("files")),
        plain_job("m", Kind::Mirror, &[&y], &t.0.join("m")),
        plain_job("v", Kind::Versioned, &[&y], &t.0.join("repo")),
        plain_job("p2", Kind::Partition, &[&y], &t.0),
    ] {
        c.check_destination(&j, None).unwrap();
    }
    // Same backup file, or the file inside a folder another job owns.
    let err = c
        .check_destination(&plain_job("p3", Kind::Partition, &[&y], &t.0.join("sys.btu")), None)
        .unwrap_err();
    assert!(err.contains("already writes"), "{err}");
    let err = c
        .check_destination(&plain_job("m", Kind::Mirror, &[&y], &t.0), None)
        .unwrap_err();
    assert!(err.contains("backup file"), "{err}");
}

#[test]
fn versioned_jobs_sharing_a_repository_keep_their_own_snapshots() {
    let t = TempDir::new("repo-shared");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let (x, y, repo) = (t.0.join("x"), t.0.join("y"), t.0.join("repo"));
    let mut brief = plain_job("brief", Kind::Versioned, &[&x], &repo);
    brief.retention = Retention {
        last: 1,
        ..Default::default()
    };
    let long = plain_job("long", Kind::Versioned, &[&y], &repo);
    for i in 0..3 {
        write(&x.join("a.txt"), &format!("x{i}"));
        write(&y.join("b.txt"), &format!("y{i}"));
        for j in [&long, &brief] {
            let rec = runner::run_job(&store, j, &mut |_| {});
            assert!(rec.ok, "{}: {}", j.name, rec.summary);
        }
    }
    let snaps = btu_core::Repo::open(&repo).unwrap().snapshots().unwrap();
    let of = |p: &Path| {
        let p = s(&std::path::absolute(p).unwrap());
        snaps
            .iter()
            .filter(|(_, s)| s.source.eq_ignore_ascii_case(&p))
            .count()
    };
    assert_eq!((of(&x), of(&y)), (1, 3), "brief's retention left long's snapshots");
}

#[test]
fn update_adds_and_never_deletes() {
    let t = TempDir::new("update");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("a.txt"), "a1");
    write(&src.join("sub/b.txt"), "b1");
    let ig = Ignore::new();
    let opts = mirror::MirrorOpts {
        delete_extra: false,
        check_copies: true,
        ..Default::default()
    };
    let s1 = mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert_eq!((s1.copied, s1.checked, s1.deleted), (2, 2, 0));
    assert!(s1.errors.is_empty(), "{:?}", s1.errors);

    write_later(&src.join("a.txt"), "a2", 5);
    fs::remove_dir_all(src.join("sub")).unwrap();
    write(&src.join("c.txt"), "c");
    write(&dst.join("stray.txt"), "s");
    let s2 = mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert!(s2.errors.is_empty(), "{:?}", s2.errors);
    assert_eq!((s2.copied, s2.updated, s2.deleted, s2.checked), (1, 1, 0, 2));
    assert_eq!(
        listing(&dst),
        ["a.txt=a2", "c.txt=c", "stray.txt=s", "sub/", "sub/b.txt=b1"]
    );
    // The replaced a.txt went to the undo bin.
    assert_eq!(read(&s2.trash.unwrap().join("a.txt")), "a1");
}

#[test]
fn old_undo_folders_are_removed_after_undo_days() {
    let t = TempDir::new("undo-days");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("a.txt"), "a");
    let bin = dst.join(".btu-deleted");
    write(&bin.join("20200101_000000/old.txt"), "old");
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let recent = btu_core::time::format(now - 86_400)
        .replace([':', '-'], "")
        .replace(' ', "_");
    write(&bin.join(&recent).join("r.txt"), "recent");
    write(&bin.join("my notes/n.txt"), "not a time: left alone");

    let mut job = plain_job("u", Kind::Update, &[&src], &dst);
    job.validate().unwrap();
    // 0: kept forever.
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert_eq!(names(&bin).len(), 3);

    job.undo_days = 3;
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(
        rec.summary.contains("1 undo folder older than 3 days removed"),
        "{}",
        rec.summary
    );
    assert_eq!(names(&bin), [recent.clone(), "my notes".into()]);

    // A day old is gone with undo_days 1.
    let (n, errs) = mirror::prune_undo(&dst, 1, now);
    assert_eq!((n, errs.len()), (1, 0));
    assert_eq!(names(&bin), ["my notes"]);
}

#[test]
fn sync_conflict_newer_keeps_only_the_newer_file() {
    let t = TempDir::new("sync-newer");
    let (a, b) = (t.0.join("a"), t.0.join("b"));
    let state = t.0.join("state.json");
    let ig = Ignore::new();
    let run =
        || sync::sync_with(&a, &b, &ig, true, Conflict::Newer, &state, &mut |_| {}).unwrap();
    write(&a.join("doc.txt"), "v0");
    fs::create_dir_all(&b).unwrap();
    run();
    write_later(&a.join("doc.txt"), "A's newer edit", 20);
    write_later(&b.join("doc.txt"), "B's edit", 10);
    let st = run();
    assert_eq!(st.conflicts, 1, "{}", st.summary());
    assert_eq!(read(&b.join("doc.txt")), "A's newer edit");
    assert_eq!(listing(&a), ["doc.txt=A's newer edit"], "no conflict copies");
    assert_eq!(listing(&a), listing(&b));
    // B's older edit went to B's undo bin.
    let bin = b.join(".btu-deleted");
    let kept = bin.join(&names(&bin)[0]).join("doc.txt");
    assert_eq!(read(&kept), "B's edit");
}

#[test]
fn new_job_fields_default_and_round_trip() {
    let old =
        r#"{"jobs":[{"name":"a","kind":"mirror","sources":["C:\\a"],"destination":"D:\\b"}]}"#;
    let c: btu_jobs::Config = serde_json::from_str(old).unwrap();
    let j = &c.jobs[0];
    assert_eq!(
        (j.undo_days, j.conflict, j.check_copies),
        (0, Conflict::KeepBoth, false)
    );
    let out = serde_json::to_string(j).unwrap();
    for k in ["undo_days", "conflict", "check_copies"] {
        assert!(!out.contains(k), "{out}");
    }
    let mut j = j.clone();
    j.kind = Kind::Sync;
    j.undo_days = 30;
    j.conflict = Conflict::Newer;
    j.check_copies = true;
    let out = serde_json::to_string(&j).unwrap();
    assert!(
        out.contains(r#""conflict":"newer""#) && out.contains(r#""undo_days":30"#),
        "{out}"
    );
    let back: Job = serde_json::from_str(&out).unwrap();
    assert_eq!(back, j);
    for k in Kind::ALL {
        assert_eq!(Kind::parse(k.as_str()), Some(k));
        assert_eq!(serde_json::to_string(&k).unwrap(), format!("\"{}\"", k.as_str()));
    }
    for c in Conflict::ALL {
        assert_eq!(Conflict::parse(c.as_str()), Some(c));
        assert_eq!(serde_json::to_string(&c).unwrap(), format!("\"{}\"", c.as_str()));
    }
    assert_eq!(Kind::parse("folders"), Some(Kind::Folders));
    assert_eq!(Kind::parse("update"), Some(Kind::Update));
    assert_eq!(Conflict::parse("keepboth"), Some(Conflict::KeepBoth));
}

#[test]
fn validate_rules_for_folders_and_update() {
    let t = TempDir::new("validate-kinds");
    let (x, y) = (t.0.join("x"), t.0.join("y"));
    let dest = t.0.join("dest");
    assert!(plain_job("f", Kind::Folders, &[&x, &y], &dest).validate().is_ok());
    let err = plain_job("f", Kind::Folders, &[&x], &x.join("in"))
        .validate()
        .unwrap_err();
    assert!(err.contains("inside the source"), "{err}");
    let err = plain_job("u", Kind::Update, &[&x, &y], &dest)
        .validate()
        .unwrap_err();
    assert!(err.contains("exactly one source"), "{err}");
    assert!(plain_job("u", Kind::Update, &[&x], &dest).validate().is_ok());
    assert!(plain_job("u", Kind::Update, &[&x], &x.join("in")).validate().is_err());
    assert!(Kind::Folders.keeps_versions() && !Kind::Update.keeps_versions());
    assert!(Kind::Partition.keeps_versions() && !Kind::Partition.uses_repo() && Kind::Partition.one_source());
}

#[test]
fn partition_job_validation_and_options() {
    use btu_core::Compression;
    use btu_jobs::{PARTITION_DEFAULT_EXCLUDES, Vss};

    let base = || Job {
        options: Default::default(),
        shared_options: None,
        new_items: Vec::new(),
        name: "sys".into(),
        kind: Kind::Partition,
        sources: vec![r"C:\".into()],
        destination: r"D:\Backups\C-Part".into(),
        skip: Vec::new(),
        skip_types: Vec::new(),
        exclude: PARTITION_DEFAULT_EXCLUDES.iter().map(|s| s.to_string()).collect(),
        max_size: None,
        schedule: Schedule::Manual,
        watch: false,
        retention: Retention::default(),
        keep_deleted: true,
        undo_days: 0,
        conflict: Conflict::KeepBoth,
        check_copies: false,
        test_restore: 20,
        verify: true,
        compare_source: false,
        full_verify_days: 30,
        compression: Some(Compression::Fast),
        full_every: 0,
        image_all_sectors: false,
        split_files: false,
        piece_mb: 0,
        vss: Vss::Require,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
        hyperv: false,
        git_loose: true,
    };

    assert!(base().validate().is_ok());

    // Must be a partition root, not a subfolder.
    let mut sub = base();
    sub.sources = vec![r"C:\Users".into()];
    assert!(sub.validate().unwrap_err().contains("not a partition root"));

    // Several partitions, and whole disks, in one job.
    let mut two = base();
    two.sources = vec![r"C:\".into(), r"E:\".into(), "disk:mbr-1234abcd".into()];
    assert!(two.validate().is_ok(), "{:?}", two.validate());
    // The destination can't be on any of them.
    two.destination = r"E:\Backups".into();
    assert!(two.validate().unwrap_err().contains("same partition"));
    let mut odd = base();
    odd.sources = vec![r"C:\".into(), "disk:".into()];
    assert!(odd.validate().unwrap_err().contains("not a partition root"));

    // Destination cannot be on the same partition.
    let mut same = base();
    same.destination = r"C:\Backups".into();
    assert!(same.validate().unwrap_err().contains("same partition"));

    // VSS is mandatory.
    for bad_vss in [Vss::Auto, Vss::Off] {
        let mut j = base();
        j.vss = bad_vss;
        assert!(j.validate().unwrap_err().contains("Volume Shadow Copy"));
    }

    // Watch is disallowed for whole partitions.
    let mut watched = base();
    watched.watch = true;
    assert!(watched.validate().unwrap_err().contains("not on every file change"));

    // Serde round-trip keeps defaults omitted and non-defaults intact.
    let mut j = base();
    j.full_every = 5;
    j.image_all_sectors = true;
    j.compression = Some(Compression::Max);
    let json = serde_json::to_string(&j).unwrap();
    assert!(json.contains(r#""kind":"partition""#), "{json}");
    assert!(json.contains(r#""full_every":5"#), "{json}");
    assert!(json.contains(r#""image_all_sectors":true"#), "{json}");
    assert!(json.contains(r#""compression":"max""#), "{json}");
    let back: Job = serde_json::from_str(&json).unwrap();
    assert_eq!(back, j);

    // Old configs that still name a partition mode load fine.
    let old = json.replace(r#""kind":"partition""#, r#""kind":"partition","partition_mode":"files""#);
    assert_eq!(serde_json::from_str::<Job>(&old).unwrap(), j);

    // One backup file, named after the job, unless the destination names one.
    assert_eq!(base().backup_file(), std::path::Path::new(r"D:\Backups\C-Part\sys.btu"));
    let mut named = base();
    named.name = r#"C: system/"boot""#.into();
    assert_eq!(named.backup_file(), std::path::Path::new(r#"D:\Backups\C-Part\C_ system__boot_.btu"#));
    named.destination = r"E:\x\mine.BTU".into();
    assert_eq!(named.backup_file(), std::path::Path::new(r"E:\x\mine.BTU"));

    // Full backups: the first, then every `full_every`.
    let v = |full: bool| btu_core::archive::Version::test_value(full);
    let mut j = base();
    assert!(btu_jobs::runner::full_due(&j, &[]));
    assert!(!btu_jobs::runner::full_due(&j, &[v(true), v(false), v(false)]));
    j.full_every = 3;
    assert!(!btu_jobs::runner::full_due(&j, &[v(true), v(false)]));
    assert!(btu_jobs::runner::full_due(&j, &[v(true), v(false), v(false)]));
    j.full_every = 1;
    assert!(btu_jobs::runner::full_due(&j, &[v(true)]));
}

/// A small partition-like image: `blocks` 64 KiB blocks, `seed` changing
/// every other one.
fn image(blocks: usize, seed: u8) -> Vec<u8> {
    let bs = 64 * 1024;
    let mut d = vec![0u8; blocks * bs];
    for (i, b) in d.iter_mut().enumerate() {
        if (i / bs) % 2 == 0 {
            *b = ((i % 251) as u8).wrapping_add(seed * ((i / bs) as u8 % 3));
        }
    }
    d
}

fn add_version(path: &Path, data: &[u8], full: bool) {
    use btu_core::archive::Archive;
    let mut a = Archive::open_for_backup(path).unwrap();
    let o = btu_core::partition::ImageOptions {
        partition: btu_core::PartitionInfo { mount: "X:\\".into(), size: data.len() as u64, ..Default::default() },
        total_bytes: data.len() as u64,
        block_size: 64 * 1024,
        used_clusters_only: false,
        vss: true,
        taken_ns: None,
        ignore: Ignore::new(),
        excluded_files: 0,
        excluded_paths: Vec::new(),
        errors: Vec::new(),
    };
    a.backup(&mut std::io::Cursor::new(data), None, &[], &o, btu_core::Compression::Fast, full, &mut |_| {})
        .unwrap();
}

#[test]
fn destinations_show_check_and_delete_versions() {
    use btu_jobs::dest::{self, ItemKind};
    let t = TempDir::new("dest");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let no = std::sync::atomic::AtomicBool::new(false);
    let src = t.0.join("src");
    write(&src.join("a.txt"), "one");

    // Partition backup: a full and two incrementals in one file.
    let p = plain_job("pc", Kind::Partition, &[&src], &t.0.join("backups"));
    fs::create_dir_all(t.0.join("backups")).unwrap();
    let file = p.backup_file();
    add_version(&file, &image(16, 0), true);
    add_version(&file, &image(16, 1), false);
    add_version(&file, &image(16, 2), false);
    let d = dest::inspect(&p);
    assert!(d.reachable && d.problem.is_none(), "{:?}", d.problem);
    assert!(d.files[0].exists && d.files[0].bytes == Some(fs::metadata(&file).unwrap().len()));
    let kinds: Vec<_> = d.items.iter().map(|i| i.kind).collect();
    assert_eq!(kinds, [ItemKind::Full, ItemKind::Incremental, ItemKind::Incremental]);
    // Only the catalogs the later backups replaced.
    let leftover = d.unused.unwrap();
    assert!(leftover < 4096);
    assert!(dest::check(&store, &p, false, &no, &mut |_| {}).is_ok());
    assert!(dest::check(&store, &p, true, &no, &mut |_| {}).is_ok());
    let c = store.load_state().checks_of("pc");
    assert!(c.quick.unwrap().ok && c.full.unwrap().ok && c.source.is_none());
    // Dropping the full leaves the incrementals whole.
    dest::delete(&p, &["1".into()]).unwrap();
    let d = dest::inspect(&p);
    assert_eq!(d.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["2", "3"]);
    assert!(d.unused.unwrap() > leftover + 1024, "the full's own blocks are unused");
    let before = fs::metadata(&file).unwrap().len();
    dest::reclaim(&p, &mut |_| {}).unwrap();
    assert!(fs::metadata(&file).unwrap().len() < before);
    assert_eq!(dest::inspect(&p).unused, Some(0));
    {
        use std::io::Read;
        let a = btu_core::archive::Archive::open(&file).unwrap();
        for (id, seed) in [(2, 1), (3, 2)] {
            let mut out = Vec::new();
            a.reader(id).unwrap().read_to_end(&mut out).unwrap();
            assert!(out == image(16, seed), "version {id} reads back");
        }
    }
    // Damage shows as a failed check, and is kept as one.
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.seek(SeekFrom::Start(8192 + 100)).unwrap();
        f.write_all(&[0xAB; 64]).unwrap();
    }
    assert!(dest::check(&store, &p, true, &no, &mut |_| {}).is_err());
    assert!(!store.load_state().checks_of("pc").full.unwrap().ok);

    // A repository: two snapshots, one deleted.
    let v = plain_job("docs", Kind::Versioned, &[&src], &t.0.join("repo"));
    for i in 0..2 {
        write(&src.join("a.txt"), &format!("v{i}"));
        let rec = runner::run_job(&store, &v, &mut |_| {});
        assert!(rec.ok, "{}", rec.summary);
    }
    let d = dest::inspect(&v);
    assert_eq!(d.items.len(), 2);
    assert!(d.items.iter().all(|i| i.kind == ItemKind::Snapshot && i.files == Some(1)));
    assert!(dest::check(&store, &v, false, &no, &mut |_| {}).is_ok());
    dest::delete(&v, &[d.items[0].id.clone()]).unwrap();
    assert_eq!(dest::inspect(&v).items.len(), 1);

    // Plain folders.
    let f = plain_job("plain", Kind::Folders, &[&src], &t.0.join("plain"));
    for _ in 0..2 {
        let rec = runner::run_job(&store, &f, &mut |_| {});
        assert!(rec.ok, "{}", rec.summary);
        std::thread::sleep(Duration::from_millis(1100));
    }
    let d = dest::inspect(&f);
    assert_eq!(d.items.len(), 2);
    let m = dest::check(&store, &f, true, &no, &mut |_| {}).unwrap();
    assert!(m.starts_with("2 versions, 2 files"), "{m}");
    dest::delete(&f, &[d.items[0].id.clone()]).unwrap();
    assert_eq!(dest::inspect(&f).items.len(), 1);

    // A mirror's replaced files.
    let mut mj = plain_job("copy", Kind::Mirror, &[&src], &t.0.join("copy"));
    mj.check_copies = true;
    runner::run_job(&store, &mj, &mut |_| {});
    write_later(&src.join("a.txt"), "changed", 2);
    let rec = runner::run_job(&store, &mj, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(store.load_state().checks_of("copy").source.unwrap().ok);
    let d = dest::inspect(&mj);
    assert_eq!(d.items.len(), 1);
    assert_eq!((d.items[0].kind, d.items[0].files), (ItemKind::Undo, Some(1)));
    dest::delete(&mj, &[d.items[0].id.clone()]).unwrap();
    assert!(dest::inspect(&mj).items.is_empty());
    assert!(!t.0.join("copy/.btu-deleted").exists());

    // A destination on a drive that isn't there.
    let gone = (b'D'..=b'Z')
        .map(|c| format!("{}:\\", c as char))
        .find(|r| !Path::new(r).exists())
        .unwrap();
    let u = plain_job("away", Kind::Mirror, &[&src], Path::new(&format!("{gone}backups")));
    let d = dest::inspect(&u);
    assert!(!d.reachable && d.problem.is_some());
}

#[test]
fn files_picked_one_by_one_are_backed_up_alone() {
    let t = TempDir::new("picked");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let root = t.0.join("src/root");
    write(&root.join("a.md"), "a");
    write(&root.join("b.py"), "b");
    write(&root.join("other.txt"), "no");
    write(&root.join("dir/x.txt"), "no");
    write(&root.join("keep/y.txt"), "y");
    let (a, b, keep) = (root.join("a.md"), root.join("b.py"), root.join("keep"));

    let dest = t.0.join("dest");
    let job = plain_job("p", Kind::Folders, &[&a, &b, &keep], &dest);
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let v = folders::list(&dest, "p");
    let got = v[0].path.join(folders::layout(&root).unwrap());
    assert_eq!(listing(&got), ["a.md=a", "b.py=b", "keep/", "keep/y.txt=y"]);

    let repo = t.0.join("repo");
    let job = plain_job("v", Kind::Versioned, &[&a, &b], &repo);
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let r = btu_core::Repo::open(&repo).unwrap();
    let snaps = r.snapshots().unwrap();
    assert_eq!(snaps.len(), 1);
    let mut paths: Vec<&str> = snaps[0].1.entries.iter().map(|e| e.path.as_str()).collect();
    paths.sort();
    assert_eq!(paths, ["a.md", "b.py"]);
    // Another job backs up the whole folder into the same repository.
    let whole = plain_job("whole", Kind::Versioned, &[&root], &repo);
    let rec = runner::run_job(&store, &whole, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    // Retention finds the job's own snapshots, and only those.
    let mut job = job;
    job.retention = Retention { last: 1, ..Default::default() };
    write(&a, "a2");
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let snaps = btu_core::Repo::open(&repo).unwrap().snapshots().unwrap();
    let only: Vec<usize> = snaps.iter().map(|(_, s)| s.ignore.only_names().len()).collect();
    assert_eq!(snaps.len(), 2, "{}", rec.summary);
    assert!(only.contains(&2) && only.contains(&0), "the picked job's newest and the whole folder's: {only:?}");
}

#[test]
fn paths_longer_than_260_characters() {
    let t = TempDir::new("long");
    let store = Store::new(Some(t.0.join("cfg/config.json")));
    let src = t.0.join("src");
    let mut deep = src.clone();
    for i in 0..8 {
        deep.push(format!("a folder with a fairly long name number {i}"));
    }
    let file = deep.join("a file with a long name as well, to be sure.txt");
    assert!(s(&file).len() > 330, "{}", s(&file).len());
    write(&file, "deep");
    let mut perm = fs::metadata(&file).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(&file, perm).unwrap();

    // Plain folders: copied, then hard-linked by the next version.
    let dest = t.0.join("dest");
    let job = plain_job("long", Kind::Folders, &[&src], &dest);
    for _ in 0..2 {
        let rec = runner::run_job(&store, &job, &mut |_| {});
        assert!(rec.ok, "{}", rec.summary);
    }
    let v = folders::list(&dest, "long");
    assert_eq!(v.len(), 2);
    let rel = file.strip_prefix(&src).unwrap();
    let copies: Vec<PathBuf> = v.iter().map(|v| v.path.join(folders::layout(&src).unwrap()).join(rel)).collect();
    assert_eq!(read(&copies[1]), "deep");
    assert_eq!(file_id(&copies[0]), file_id(&copies[1]), "linked, not copied again");

    // Mirror.
    let m = t.0.join("mirror");
    let job = plain_job("m", Kind::Mirror, &[&src], &m);
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert_eq!(read(&m.join(rel)), "deep");

    // Versioned: backed up and restored with its attributes.
    let repo = t.0.join("repo");
    let job = plain_job("v", Kind::Versioned, &[&src], &repo);
    let rec = runner::run_job(&store, &job, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let r = btu_core::Repo::open(&repo).unwrap();
    let snap = r.snapshots().unwrap().remove(0).1;
    let out = t.0.join("restored");
    let st = btu_core::restore::restore(&r, &snap, &out, None, true, &mut |_, _| {}).unwrap();
    assert!(st.errors.is_empty(), "{:?}", st.errors);
    let back = out.join(rel);
    assert_eq!(read(&back), "deep");
    assert!(fs::metadata(&back).unwrap().permissions().readonly(), "attributes set on a long path");

    // Clear read-only so the temp folder can be removed.
    for p in [&file, &back, &copies[0], &m.join(rel)] {
        if let Ok(md) = fs::metadata(p) {
            let mut perm = md.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(p, perm);
        }
    }
}

#[test]
fn settings_are_brought_over_once_from_the_old_folder() {
    let t = TempDir::new("takeover");
    let old = t.0.join("ProgramData").join("BackThatUp");
    write(&old.join("config.json"), "{\"jobs\":[]}");
    write(&old.join("state.json"), "{}");
    write(&old.join("sync").join("Docs.json"), "{}");
    write(&old.join("scheduler.lock"), "");
    let store = Store::new(Some(t.0.join("exe").join("config.json")));

    let msg = store.take_over_from(&old).expect("something to bring over");
    assert!(msg.contains("config.json"), "{msg}");
    assert!(store.config_path.is_file());
    assert!(store.state_path().is_file());
    assert!(store.sync_state_path("Docs").is_file());
    assert!(!old.join("config.json").exists(), "the old job file is removed");
    assert!(!old.join("sync").exists());
    assert!(!store.dir().join("scheduler.lock").exists(), "only lasting settings move");
    assert!(!old.exists(), "the emptied old folder is removed");

    // Once only: an existing job file next to the program is never replaced.
    write(&old.join("config.json"), "{\"jobs\":[]}");
    assert!(store.take_over_from(&old).is_none());
    assert!(old.join("config.json").exists());
}

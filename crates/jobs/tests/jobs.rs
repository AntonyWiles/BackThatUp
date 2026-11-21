//! Mirror and sync behaviour on real folders, and running a saved job.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use btu_core::Ignore;
use btu_jobs::{Job, Kind, Retention, Schedule, SkipList, Store, mirror, runner, sync};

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
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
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
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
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
        vss: btu_jobs::Vss::Off,
        enabled: true,
        catch_up: true,
        skip_on_battery: false,
        shared_skip: true,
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
        name: "m".into(),
        kind: Kind::Mirror,
        destination: s(&t.0.join("copy")),
        shared_skip: false,
        ..job.clone()
    };
    let rec = runner::run_job(&store, &all, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    let copy = listing(&t.0.join("copy"));
    assert_eq!(copy.len(), 11, "{copy:?}");
    assert!(copy.contains(&"disc.iso=x".to_string()));

    // ...and with it on, the mirror leaves the same things out.
    let some = Job {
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

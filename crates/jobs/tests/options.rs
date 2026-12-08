//! Decisions, compare and copy options, shared option sets, folders that
//! take no new items, the run history and drives named by serial number.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use btu_core::Ignore;
use btu_jobs::options::{self, Compare, CopyOpts, Decisions, Differ, EmptyDest, EmptySource, OnlyDest, OnlySource};
use btu_jobs::{Config, Conflict, Job, SharedOptions, Store, SyncDeleted, fsutil, mirror, runner, sync, volume};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("btu-o-{tag}-{}", std::process::id()));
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

/// Write with the modified time `secs` from now.
fn write_at(p: &Path, data: &str, secs: i64) {
    write(p, data);
    let t = if secs >= 0 {
        SystemTime::now() + Duration::from_secs(secs as u64)
    } else {
        SystemTime::now() - Duration::from_secs((-secs) as u64)
    };
    fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap()
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn job(name: &str, kind: &str, src: &Path, dst: &str) -> Job {
    serde_json::from_value(serde_json::json!({
        "name": name, "kind": kind, "sources": [s(src)], "destination": dst,
    }))
    .unwrap()
}

#[test]
fn mirror_decides_each_case_as_told() {
    let t = TempDir::new("decide");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("new.txt"), "n");
    write_at(&src.join("both.txt"), "old source", -100);
    write_at(&dst.join("both.txt"), "newer dest!", -10);
    write(&dst.join("extra.txt"), "x");
    fs::create_dir_all(src.join("empty_src")).unwrap();
    fs::create_dir_all(dst.join("empty_dst")).unwrap();
    let ig = Ignore::new();

    let mut opts = mirror::MirrorOpts {
        keep_deleted: false,
        decisions: Decisions {
            only_source: OnlySource::Skip,
            only_dest: OnlyDest::Keep,
            differ: Differ::IfNewer,
            empty_source: EmptySource::Skip,
            empty_dest: EmptyDest::Keep,
            ..Default::default()
        },
        ..Default::default()
    };
    let st = mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert!(st.errors.is_empty(), "{:?}", st.errors);
    assert!(!dst.join("new.txt").exists(), "only in the source: left out");
    assert_eq!(read(&dst.join("both.txt")), "newer dest!", "the source's is older");
    assert!(dst.join("extra.txt").exists() && dst.join("empty_dst").is_dir());
    assert!(!dst.join("empty_src").exists());
    assert_eq!((st.only_source, st.only_dest, st.by_size, st.skipped), (1, 1, 1, 2));

    // The newer one wins either way; what only the destination has goes
    // back to the source.
    opts.decisions.differ = Differ::Newer;
    opts.decisions.only_dest = OnlyDest::CopyBack;
    opts.decisions.only_source = OnlySource::Copy;
    let st = mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert!(st.errors.is_empty(), "{:?}", st.errors);
    assert_eq!(read(&src.join("both.txt")), "newer dest!");
    assert_eq!(read(&src.join("extra.txt")), "x");
    assert_eq!(read(&dst.join("new.txt")), "n");
    assert_eq!(st.copied_back, 2);
    let c = st.counts();
    assert_eq!((c.changed, c.only_source, c.only_dest), (3, 1, 1));

    // A mirror told to keep what only the destination has deletes nothing;
    // an update told to delete it does.
    write(&dst.join("stray.txt"), "s");
    opts.decisions = Decisions { only_dest: OnlyDest::Keep, ..Default::default() };
    mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert!(dst.join("stray.txt").exists());
    opts.delete_extra = false;
    opts.decisions.only_dest = OnlyDest::Delete;
    mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert!(!dst.join("stray.txt").exists());
    assert!(!dst.join("empty_dst").exists(), "empty folders follow the files");
}

#[test]
fn compare_options_tell_files_apart() {
    let t = TempDir::new("compare");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write_at(&src.join("a.txt"), "aaaa", -100);
    let ig = Ignore::new();
    let mut opts = mirror::MirrorOpts {
        compare: Compare { tolerance_secs: 10, ..Default::default() },
        ..Default::default()
    };
    // A first run, so the next one trusts sizes and times of files that
    // haven't changed since.
    mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    write_at(&dst.join("a.txt"), "bbbb", -95);
    // Same size, times 5 s apart: the same, within the tolerance.
    let st = mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert_eq!((st.unchanged, st.updated), (1, 0));
    assert_eq!(read(&dst.join("a.txt")), "bbbb");
    // Comparing contents sees the difference.
    opts.compare.content = true;
    let st = mirror::mirror_with(&src, &dst, &ig, &opts, &mut |_, _| {}).unwrap();
    assert_eq!((st.updated, st.by_date), (1, 1));
    assert_eq!(read(&dst.join("a.txt")), "aaaa");
}

#[test]
fn copy_options_carry_what_is_asked() {
    let t = TempDir::new("copyopts");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("ro.txt"), "r");
    let mut perm = fs::metadata(src.join("ro.txt")).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(src.join("ro.txt"), perm).unwrap();
    let created = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    {
        use std::os::windows::fs::FileTimesExt;
        let f = fs::File::options().write(true).open(src.join("ro.txt"));
        // Read-only now: set the time through a handle opened for attributes.
        drop(f);
        use std::os::windows::fs::OpenOptionsExt;
        let f = fs::OpenOptions::new().access_mode(0x100).open(src.join("ro.txt")).unwrap();
        f.set_times(fs::FileTimes::new().set_created(created)).unwrap();
    }
    let o = CopyOpts { attributes: false, created: true, permissions: true, ..Default::default() };
    fsutil::copy_file_with(&src.join("ro.txt"), &dst.join("ro.txt"), &o).unwrap();
    let md = fs::metadata(dst.join("ro.txt")).unwrap();
    assert!(!md.permissions().readonly(), "attributes dropped");
    assert_eq!(md.created().unwrap(), created);

    // Retries: a failing step is tried again.
    let mut tries = 0;
    let quick = CopyOpts { retries: 2, retry_wait: 0, ..Default::default() };
    let r: Result<(), String> = fsutil::retry(&quick, || {
        tries += 1;
        if tries < 3 { Err("locked".into()) } else { Ok(()) }
    });
    assert!(r.is_ok() && tries == 3);
    tries = 0;
    let r: Result<(), String> = fsutil::retry(&quick, || {
        tries += 1;
        Err("locked".into())
    });
    assert!(r.is_err() && tries == 3);
}

#[test]
fn sync_conflicts_and_deletes_as_told() {
    let t = TempDir::new("syncopts");
    let (a, b) = (t.0.join("a"), t.0.join("b"));
    let state = t.0.join("state.json");
    write(&a.join("f.txt"), "one");
    write(&a.join("gone.txt"), "g");
    fs::create_dir_all(&b).unwrap();
    let ig = Ignore::new();
    let mut o = sync::SyncOpts::default();
    sync::sync_opts(&a, &b, &ig, &o, &state, &mut |_| {}).unwrap();
    assert_eq!(read(&b.join("f.txt")), "one");

    // Changed on both sides: the source wins though it is older.
    write_at(&a.join("f.txt"), "a side", 5);
    write_at(&b.join("f.txt"), "b side, newer", 50);
    o.conflict = Conflict::Source;
    let st = sync::sync_opts(&a, &b, &ig, &o, &state, &mut |_| {}).unwrap();
    assert_eq!(st.conflicts, 1);
    assert_eq!(read(&b.join("f.txt")), "a side");

    // Skip: both stay, and the run names the file.
    write_at(&a.join("f.txt"), "a again", 100);
    write_at(&b.join("f.txt"), "b again!", 150);
    o.conflict = Conflict::Skip;
    let st = sync::sync_opts(&a, &b, &ig, &o, &state, &mut |_| {}).unwrap();
    assert_eq!(st.left, ["f.txt"]);
    assert_eq!((read(&a.join("f.txt")).as_str(), read(&b.join("f.txt")).as_str()), ("a again", "b again!"));

    // Deleted on one side: copied back instead of deleted on the other.
    fs::remove_file(b.join("gone.txt")).unwrap();
    o.decisions.sync_deleted = SyncDeleted::Restore;
    let st = sync::sync_opts(&a, &b, &ig, &o, &state, &mut |_| {}).unwrap();
    assert_eq!(st.restored, 1);
    assert_eq!(read(&b.join("gone.txt")), "g");
    assert!(a.join("gone.txt").exists());
}

#[test]
fn history_keeps_the_newest_runs_and_follows_a_rename() {
    let t = TempDir::new("history");
    let store = Store::new(Some(t.0.join("config.json")));
    let mut j = job("h", "mirror", &t.0.join("src"), &s(&t.0.join("dst")));
    j.options.keep_runs = 2;
    store.save(&Config { jobs: vec![j], ..Default::default() }).unwrap();
    for i in 0..3u64 {
        let rec = btu_jobs::RunRecord { started: i, finished: i, ok: i != 1, ..Default::default() };
        store.record("h", rec).unwrap();
    }
    let runs = store.runs("h");
    assert_eq!(runs.iter().map(|r| r.started).collect::<Vec<_>>(), [2, 1]);
    store.rename_runs("h", "h2").unwrap();
    assert!(store.runs("h").is_empty());
    assert_eq!(store.runs("h2").len(), 2);
    assert_eq!(store.load_state().last.get("h2").map(|r| r.started), Some(2));
    assert_eq!(store.load_state().last_ok.get("h2").map(|r| r.started), Some(2));
    store.trim_runs("h2", 0).unwrap();
    assert!(!store.runs_path("h2").exists());
}

#[test]
fn shared_options_win_over_the_jobs_own() {
    let t = TempDir::new("shared");
    let mut j = job("j", "mirror", &t.0, r"E:\x");
    j.options.keep_runs = 7;
    let mut cfg = Config { jobs: vec![j.clone()], ..Default::default() };
    assert_eq!(j.options_in(&cfg).keep_runs, 7);
    cfg.shared.push(SharedOptions {
        name: "Careful".into(),
        options: options::Options { keep_runs: 3, ..Default::default() },
    });
    j.shared_options = Some("Careful".into());
    assert_eq!(j.options_in(&cfg).keep_runs, 3);
    // A set that is gone: the job's own again.
    cfg.shared.clear();
    assert_eq!(j.options_in(&cfg).keep_runs, 7);
}

#[test]
fn a_folder_that_takes_no_new_files() {
    let t = TempDir::new("newitems");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("docs/old.txt"), "o");
    fs::create_dir_all(src.join("docs/sub")).unwrap();
    let store = Store::new(Some(t.0.join("config.json")));
    let mut j = job("n", "mirror", &src, &s(&dst));
    options::set_new_items(&mut j.new_items, &s(&src.join("docs")), false, true).unwrap();
    assert_eq!(j.new_items[0].known, ["old.txt", "sub"]);
    write(&src.join("docs/new.txt"), "n");
    write(&src.join("docs/sub/deep.txt"), "d");
    write(&src.join("top.txt"), "t");
    store.save(&Config { jobs: vec![j.clone()], ..Default::default() }).unwrap();
    let rec = runner::run_job(&store, &j, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert!(dst.join("docs/old.txt").exists() && dst.join("top.txt").exists());
    assert!(!dst.join("docs/new.txt").exists() && !dst.join("docs/sub/deep.txt").exists());
    let c = rec.counts.unwrap();
    assert_eq!(c.changed, 2);
    let info = rec.info.unwrap();
    assert!(!info.computer.is_empty() && info.dest_free.is_some());

    // Ticked by hand: no longer new.
    options::know(&mut j.new_items, &s(&src.join("docs/new.txt")));
    // The same as the folder above: the rule goes.
    let mut gone = j.new_items.clone();
    options::set_new_items(&mut gone, &s(&src.join("docs")), true, true).unwrap();
    assert!(gone.is_empty());
    store.save(&Config { jobs: vec![j.clone()], ..Default::default() }).unwrap();
    assert!(runner::run_job(&store, &j, &mut |_| {}).ok);
    assert!(dst.join("docs/new.txt").exists() && !dst.join("docs/sub/deep.txt").exists());
    assert_eq!(store.runs("n").len(), 2);
}

#[test]
fn a_destination_named_by_its_drives_serial_number() {
    let t = TempDir::new("serial");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    write(&src.join("a.txt"), "a");
    let w = volume::where_is(&s(&t.0));
    assert!(!w.serial.is_empty());
    let root = volume::root_of(&s(&t.0)).unwrap();
    let rest = s(&dst)[root.len()..].to_string();
    let named = format!("%SERIAL={}%\\{rest}", w.serial);
    let store = Store::new(Some(t.0.join("config.json")));
    let j = job("v", "mirror", &src, &named);
    j.validate().unwrap();
    assert_eq!(j.resolved().unwrap().destination, s(&dst));
    store.save(&Config { jobs: vec![j.clone()], ..Default::default() }).unwrap();
    let rec = runner::run_job(&store, &j, &mut |_| {});
    assert!(rec.ok, "{}", rec.summary);
    assert_eq!(read(&dst.join("a.txt")), "a");
    assert_eq!(rec.info.unwrap().dest_serial, w.serial);
    assert!(volume::alternatives(&s(&dst)).contains(&named));

    // A drive that isn't plugged in: the job still saves, but can't run.
    let away = job("w", "mirror", &src, r"%SERIAL=0000-0001%\backups");
    away.validate().unwrap();
    let rec = runner::run_job(&store, &away, &mut |_| {});
    assert!(!rec.ok && rec.summary.contains("0000-0001"), "{}", rec.summary);
}

//! Real shadow copies. They need administrator rights; without them the
//! tests check the error is the access-denied one and stop there.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use btu_core::backup::{self, Options};
use btu_core::{Compression, Ignore, Repo, restore};
use btu_vss::ShadowSet;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("btu-vss-{tag}-{}", std::process::id()));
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

/// Open `path` for writing with no sharing at all, as a database would.
fn lock(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path)
        .unwrap()
}

/// Only one shadow copy set can be made at a time.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A shadow set, or `None` (after checking why) when not elevated.
fn shadow(paths: &[&Path]) -> Option<ShadowSet> {
    match ShadowSet::create(paths) {
        Ok(s) => Some(s),
        Err(e) if e.contains("0x80070005") => {
            eprintln!("skipped: not running as administrator ({e})");
            None
        }
        Err(e) => panic!("shadow copy failed: {e}"),
    }
}

#[test]
fn backs_up_a_locked_file_from_a_shadow_copy() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let t = TempDir::new("locked");
    let src = t.0.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("plain.txt"), b"plain").unwrap();
    let locked_path = src.join("sub").join("db.bin");
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    fs::write(&locked_path, &data).unwrap();
    let mut held = lock(&locked_path);

    // Read live, the locked file can't be read.
    let mut repo = Repo::init(&t.0.join("repo"), Compression::None).unwrap();
    let (_, live, _) = backup::backup(&mut repo, &src, &Ignore::new(), &mut |_| {}).unwrap();
    assert_eq!(live.errors.len(), 1, "{:?}", live.errors);
    assert!(!live.vss);

    let Some(set) = shadow(&[&src]) else { return };
    assert!(set.unsupported.is_empty(), "{:?}", set.unsupported);
    let root = set.map(&src).expect("source is on a copied volume");
    assert!(root.to_string_lossy().starts_with(r"\\?\GLOBALROOT\Device\"));

    // Changes after the copy was taken are not in it.
    held.write_all(b"written after the snapshot").unwrap();
    fs::write(src.join("later.txt"), b"too late").unwrap();

    let opts = Options {
        read_from: Some(root),
        taken_ns: Some(set.taken_ns),
        partition: None,
    };
    let (_, snap, stats) =
        backup::backup_with(&mut repo, &src, &Ignore::new(), &opts, &mut |_| {}).unwrap();
    drop(set);
    drop(held);

    assert!(snap.errors.is_empty(), "{:?}", snap.errors);
    assert!(snap.vss);
    assert_eq!(snap.time_ns, opts.taken_ns.unwrap());
    // Recorded under the real source, not the shadow device.
    assert!(snap.source.eq_ignore_ascii_case(&src.to_string_lossy()));
    assert_eq!(stats.files, 2);
    let mut paths: Vec<_> = snap.entries.iter().map(|e| e.path.as_str()).collect();
    paths.sort();
    assert_eq!(paths, ["plain.txt", "sub", "sub/db.bin"]);

    let out = t.0.join("out");
    restore::restore(&repo, &snap, &out, None, true, &mut |_, _| {}).unwrap();
    assert_eq!(fs::read(out.join("sub").join("db.bin")).unwrap(), data);
    assert_eq!(fs::read(out.join("plain.txt")).unwrap(), b"plain");
}

#[test]
fn shadow_copies_are_deleted_on_drop() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let t = TempDir::new("drop");
    let Some(set) = shadow(&[&t.0]) else { return };
    let root = set.map(&t.0).unwrap();
    assert!(fs::metadata(&root).unwrap().is_dir());
    drop(set);
    assert!(fs::metadata(&root).is_err(), "{} still exists", root.display());
}

#[test]
fn network_paths_are_reported_unsupported() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let t = TempDir::new("mixed");
    let Some(set) = shadow(&[t.0.as_path(), Path::new(r"\\localhost\nonexistent\x")]) else {
        return;
    };
    assert_eq!(set.unsupported.len(), 1, "{:?}", set.unsupported);
    assert!(set.map(Path::new(r"\\localhost\nonexistent\x")).is_none());
    assert!(set.map(&t.0).is_some());
}

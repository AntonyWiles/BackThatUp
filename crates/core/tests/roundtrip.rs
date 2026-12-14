//! End-to-end: back up a folder, change it, back up again, restore both
//! snapshots and compare byte-for-byte; then damage the repository and make
//! sure verify and restore notice.

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use btu_core::{Compression, Ignore, Repo, backup, restore, verify};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("btu-{tag}-{}", std::process::id()));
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

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Every file and folder under `root`, relative, with contents for files.
fn tree(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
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
            if p.is_dir() {
                out.push((rel, None));
                stack.push(p);
            } else {
                out.push((rel, Some(fs::read(&p).unwrap())));
            }
        }
    }
    out.sort();
    out
}

fn no_progress(_: &backup::Progress) {}

/// Set every file's modified time to an hour ago, so the next backup can
/// trust it when unchanged (files modified just before a backup are re-read
/// by the one after it).
fn age(root: &Path) {
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let f = fs::File::options().write(true).open(&p).unwrap();
                f.set_modified(hour_ago).unwrap();
            }
        }
    }
}

#[test]
fn backup_change_restore_verify() {
    let tmp = TempDir::new("roundtrip");
    let src = tmp.0.join("src");
    let repo_dir = tmp.0.join("repo");

    // Source tree: a big file (several chunks), small files, an empty file,
    // an empty folder, nesting, a hidden file and a non-ASCII name.
    fs::create_dir_all(src.join("docs/deep/er")).unwrap();
    fs::create_dir_all(src.join("empty")).unwrap();
    let big = noise(9 * 1024 * 1024, 7);
    fs::write(src.join("big.bin"), &big).unwrap();
    fs::write(src.join("docs/a.txt"), b"hello ".repeat(5000)).unwrap();
    fs::write(src.join("docs/deep/er/b.txt"), b"nested").unwrap();
    fs::write(src.join("docs/empty.txt"), b"").unwrap();
    fs::write(src.join("docs/caf\u{e9} \u{1F600}.txt"), b"unicode").unwrap();
    fs::write(src.join("hidden.cfg"), b"secret-ish").unwrap();
    std::process::Command::new("attrib")
        .arg("+h")
        .arg(src.join("hidden.cfg"))
        .status()
        .unwrap();
    age(&src);
    let before = tree(&src);

    // First backup.
    let mut repo = Repo::init(&repo_dir, Compression::Balanced).unwrap();
    let (id1, snap1, s1) =
        backup::backup(&mut repo, &src, &Ignore::new(), &mut no_progress).unwrap();
    assert_eq!(s1.files, 6);
    assert_eq!(s1.dirs, 4);
    assert_eq!(s1.errors, 0);
    assert!(
        s1.new_chunks >= 5,
        "big file should be split: {}",
        s1.new_chunks
    );
    assert_eq!(snap1.entries.len(), 10);

    // Change one byte in the middle of the big file and add a file.
    let mut big2 = big.clone();
    big2[4 * 1024 * 1024 + 123] ^= 0xff;
    fs::write(src.join("big.bin"), &big2).unwrap();
    fs::write(src.join("new.txt"), b"added later").unwrap();
    let after = tree(&src);

    // Second backup: reuses unchanged files, stores only the changed chunk(s).
    let mut repo = Repo::open(&repo_dir).unwrap();
    let (id2, _, s2) = backup::backup(&mut repo, &src, &Ignore::new(), &mut no_progress).unwrap();
    assert_eq!(s2.files, 7);
    assert_eq!(
        s2.unchanged_files, 5,
        "only big.bin and new.txt should be read"
    );
    assert!(
        s2.new_chunks <= 3,
        "a 1-byte edit should store ~1 new chunk, stored {}",
        s2.new_chunks
    );
    assert!(s2.bytes_stored < 5 * 1024 * 1024);

    // Restore both and compare with what the source looked like at the time.
    for (id, expected) in [(&id1, &before), (&id2, &after)] {
        let (_, snap) = repo.find_snapshot(&id[..8]).unwrap();
        let out = tmp.0.join(format!("restore-{}", &id[..8]));
        let st = restore::restore(&repo, &snap, &out, None, true, &mut |_, _| {}).unwrap();
        assert!(st.errors.is_empty(), "{:?}", st.errors);
        assert_eq!(&tree(&out), expected, "snapshot {}", &id[..8]);
    }

    // Times and attributes come back.
    let out = tmp.0.join(format!("restore-{}", &id2[..8]));
    let m_src = fs::metadata(src.join("docs/a.txt")).unwrap();
    let m_out = fs::metadata(out.join("docs/a.txt")).unwrap();
    assert_eq!(m_src.modified().unwrap(), m_out.modified().unwrap());
    assert_ne!(
        fs::metadata(out.join("hidden.cfg"))
            .unwrap()
            .file_attributes()
            & 0x2,
        0
    );

    // Partial restore of one folder.
    let part = tmp.0.join("partial");
    let (_, snap) = repo.find_snapshot("latest").unwrap();
    let st = restore::restore(&repo, &snap, &part, Some("docs/deep"), true, &mut |_, _| {}).unwrap();
    assert_eq!(st.files, 1);
    assert_eq!(
        fs::read(part.join("docs/deep/er/b.txt")).unwrap(),
        b"nested"
    );

    // Refuses to restore over existing data.
    assert!(restore::restore(&repo, &snap, &part, None, false, &mut |_, _| {}).is_err());

    // A clean repository verifies.
    let r = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(r.ok(), "{r:?}");
    assert_eq!(r.snapshots, 2);
    assert_eq!(r.unreferenced, 0);

    // Damage one chunk: full verify must catch it, quick verify can't.
    let victim = snap
        .entries
        .iter()
        .find(|e| e.path == "big.bin")
        .unwrap()
        .chunks[0];
    let (chunk_file, offset, len) = repo.chunk_location(&victim).unwrap();
    let mut bytes = fs::read(&chunk_file).unwrap();
    bytes[(offset + len / 2) as usize] ^= 0x01;
    fs::write(&chunk_file, bytes).unwrap();

    let mut repo = Repo::open(&repo_dir).unwrap();
    assert!(
        verify::verify(&mut repo, false, &mut |_, _| {})
            .unwrap()
            .ok()
    );
    let r = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert_eq!(r.damaged.len(), 1);
    assert_eq!(r.damaged[0].0, victim);

    // Restore reports the damaged file instead of silently writing bad data.
    let bad = tmp.0.join("bad");
    let st = restore::restore(&repo, &snap, &bad, Some("big.bin"), true, &mut |_, _| {}).unwrap();
    assert_eq!(st.files, 0);
    assert_eq!(st.errors.len(), 1);

    // Delete a chunk: quick verify catches that.
    let mut repo = Repo::open(&repo_dir).unwrap();
    repo.delete_chunk(&victim).unwrap();
    let mut repo = Repo::open(&repo_dir).unwrap();
    let r = verify::verify(&mut repo, false, &mut |_, _| {}).unwrap();
    assert_eq!(r.missing, vec![victim]);
}

#[test]
fn init_refuses_non_empty_folder() {
    let tmp = TempDir::new("init");
    fs::write(tmp.0.join("x"), b"x").unwrap();
    assert!(Repo::init(&tmp.0, Compression::None).is_err());
    assert!(Repo::open(&tmp.0).is_err());
}

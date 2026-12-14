//! Chunks are stored in a few big pack files, not one file each; older
//! repositories with one file per chunk keep working.

use std::fs;
use std::path::{Path, PathBuf};

use btu_core::{ChunkId, Compression, Ignore, Repo, backup, forget, object, restore, testrestore, verify};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("btu-packs-{tag}-{}", std::process::id()));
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

fn none(_: &backup::Progress) {}

fn files_under(dir: &Path) -> usize {
    let mut n = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn a_big_file_becomes_a_few_pack_files_and_checks_in_one_read() {
    let t = TempDir::new("big");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let data = noise(40 << 20, 7);
    fs::write(src.join("big.bin"), &data).unwrap();
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::Fast).unwrap();
    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert!(s.new_chunks > 10, "{} chunks", s.new_chunks);
    // One pack and its index, however many chunks.
    assert_eq!(files_under(&repo_dir.join("packs")), 2);
    assert_eq!(files_under(&repo_dir.join("chunks")), 0);

    let (r, good) = testrestore::check_against_source(&repo, &snap, &mut |_, _| {}).unwrap();
    assert!(r.ok(), "{:?}", r.failures);
    assert_eq!((r.checked, r.identical), (1, 1));
    assert_eq!(good.len() as u64, s.new_chunks);

    let out = t.0.join("out");
    restore::restore(&repo, &snap, &out, None, true, &mut |_, _| {}).unwrap();
    assert!(fs::read(out.join("big.bin")).unwrap() == data);

    // Damage one chunk: the compare finds it, and a full check that skips
    // what the compare already read doesn't read it again.
    let victim = snap.entries[0].chunks[3];
    let (file, offset, len) = repo.chunk_location(&victim).unwrap();
    let mut b = fs::read(&file).unwrap();
    b[(offset + len / 2) as usize] ^= 1;
    fs::write(&file, b).unwrap();
    let repo = Repo::open(&repo_dir).unwrap();
    let (r, good) = testrestore::check_against_source(&repo, &snap, &mut |_, _| {}).unwrap();
    assert_eq!(r.failures.len(), 1, "{:?}", r.failures);
    assert!(!good.contains(&victim));
    let mut repo = Repo::open(&repo_dir).unwrap();
    let v = verify::verify_except(&mut repo, true, &good, &mut |_, _| {}).unwrap();
    assert_eq!(v.damaged.len(), 1);
    assert_eq!(v.damaged[0].0, victim);

    // Repair rewrites the pack without it; the rest still reads.
    assert_eq!(verify::remove_damaged(&mut repo, &v).unwrap(), 1);
    let v = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert_eq!(v.missing, vec![victim]);
    assert!(v.damaged.is_empty());
    assert_eq!(files_under(&repo_dir.join("packs")), 2);
}

#[test]
fn old_one_file_per_chunk_repositories_still_work() {
    let t = TempDir::new("loose");
    let repo_dir = t.0.join("repo");
    drop(Repo::init(&repo_dir, Compression::None).unwrap());
    // Make it look like a repository from before packs.
    let cfg = repo_dir.join("config");
    let text = fs::read_to_string(&cfg).unwrap().replace("\"format\": 2", "\"format\": 1");
    fs::write(&cfg, text).unwrap();
    let old = b"stored the old way".to_vec();
    let id = ChunkId::of(&old);
    let hex = id.to_hex();
    let dir = repo_dir.join("chunks").join(&hex[..2]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(&hex), object::encode(&old, Compression::None)).unwrap();

    let mut repo = Repo::open(&repo_dir).unwrap();
    assert_eq!(repo.config.format, 1);
    assert_eq!(repo.get_chunk(&id).unwrap(), old);
    assert!(!repo.queue_chunk(id, old.clone()).unwrap(), "already stored");

    // New chunks go to a pack, and the repository is marked as having packs.
    let new = b"stored in a pack".to_vec();
    let nid = ChunkId::of(&new);
    assert!(repo.queue_chunk(nid, new.clone()).unwrap());
    repo.flush().unwrap();
    let mut repo = Repo::open(&repo_dir).unwrap();
    assert_eq!(repo.config.format, 2);
    assert_eq!(repo.chunk_ids().unwrap().len(), 2);
    assert_eq!(repo.get_chunk(&id).unwrap(), old);
    assert_eq!(repo.get_chunk(&nid).unwrap(), new);

    repo.delete_chunk(&id).unwrap();
    assert!(!dir.join(&hex).exists());
    assert_eq!(repo.chunk_ids().unwrap().len(), 1);
}

#[test]
fn prune_rewrites_packs_keeping_what_is_still_used() {
    let t = TempDir::new("prune");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let keep = noise(3 << 20, 10);
    fs::write(src.join("keep.bin"), &keep).unwrap();
    fs::write(src.join("v.bin"), noise(3 << 20, 20)).unwrap();
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::None).unwrap();
    backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    let v2 = noise(3 << 20, 30);
    fs::write(src.join("v.bin"), &v2).unwrap();
    backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();

    let policy = forget::Policy { last: 1, ..Default::default() };
    forget::forget(&mut repo, &policy, false).unwrap();
    let p = forget::prune(&mut repo, false, &mut |_, _| {}).unwrap();
    assert!(p.chunks_removed > 0);
    assert!(p.bytes_freed >= 2 << 20, "{} freed", p.bytes_freed);

    let mut repo = Repo::open(&repo_dir).unwrap();
    let v = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
    assert!(v.ok() && v.unreferenced == 0, "{v:?}");
    let (_, snap) = repo.find_snapshot("latest").unwrap();
    let out = t.0.join("out");
    restore::restore(&repo, &snap, &out, None, true, &mut |_, _| {}).unwrap();
    assert!(fs::read(out.join("keep.bin")).unwrap() == keep);
    assert!(fs::read(out.join("v.bin")).unwrap() == v2);
    // No pack is left without its index, nor a temporary file.
    for e in fs::read_dir(repo_dir.join("packs")).unwrap().flatten() {
        let p = e.path();
        match p.extension().unwrap().to_str().unwrap() {
            "pack" => assert!(p.with_extension("idx").exists()),
            "idx" => assert!(p.with_extension("pack").exists()),
            other => panic!("unexpected .{other}"),
        }
    }
}

#[test]
fn an_incremental_compare_reads_back_only_what_the_run_added() {
    let t = TempDir::new("incr");
    let src = t.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("same.bin"), noise(4 << 20, 1)).unwrap();
    let mut big = noise(8 << 20, 2);
    fs::write(src.join("grows.bin"), &big).unwrap();
    let repo_dir = t.0.join("repo");
    let mut repo = Repo::init(&repo_dir, Compression::Fast).unwrap();
    backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();

    // Next run: one file is untouched, the other gets data appended.
    std::thread::sleep(std::time::Duration::from_millis(50));
    big.extend(noise(1 << 20, 3));
    fs::write(src.join("grows.bin"), &big).unwrap();
    let (_, snap, s) = backup::backup(&mut repo, &src, &Ignore::new(), &mut none).unwrap();
    assert!(!s.new_ids.is_empty());
    let added: u64 = s.new_ids.values().sum();
    assert!(added < 4 << 20, "{added} bytes added");

    let mut seen_total = 0;
    let (r, good) = testrestore::check_new_against_source(&repo, &snap, Some(&s.new_ids), &mut |_, t| {
        seen_total = t
    })
    .unwrap();
    assert!(r.ok(), "{:?}", r.failures);
    // Only the changed file, and only its new chunks, were read back.
    assert_eq!((r.checked, r.identical), (1, 1));
    assert_eq!(good.len(), s.new_ids.len());
    assert_eq!(seen_total, added);
}

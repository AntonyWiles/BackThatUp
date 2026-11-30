//! Partition image write speed, old layout (one file per block) against the
//! single image file. Ignored by default; run with
//!
//! ```text
//! $env:BTU_BENCH_DEST='T:\bench'; cargo test --release -p btu-core --test image_speed -- --ignored --nocapture
//! ```
//!
//! `BTU_BENCH_GIB` sets the partition size (default 2).

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::Instant;

use btu_core::partition::{self, ImageOptions};
use btu_core::{ChunkId, Compression, Ignore, PartitionInfo, Repo};

const BLOCK: u64 = 1 << 20;

/// A made-up partition: alternating compressible and random 1 MiB blocks,
/// generated on the fly.
struct Fake {
    len: u64,
    pos: u64,
}

fn fill_block(index: u64, buf: &mut [u8]) {
    if index.is_multiple_of(2) {
        let text = b"the quick brown fox jumps over the lazy dog 0123456789 ";
        for (i, b) in buf.iter_mut().enumerate() {
            *b = text[(i + index as usize) % text.len()];
        }
    } else {
        let mut x = index.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for c in buf.chunks_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let bytes = x.to_le_bytes();
            c.copy_from_slice(&bytes[..c.len()]);
        }
    }
}

impl Read for Fake {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        // Whole blocks only: the imager reads block-aligned.
        let n = (out.len() as u64).min(self.len - self.pos).min(BLOCK) as usize;
        fill_block(self.pos / BLOCK, &mut out[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Fake {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        if let SeekFrom::Start(p) = to {
            self.pos = p;
        }
        Ok(self.pos)
    }
}

fn mbps(bytes: u64, secs: f64) -> f64 {
    bytes as f64 / secs / 1e6
}

#[test]
#[ignore]
fn image_write_speed() {
    let dest = PathBuf::from(std::env::var("BTU_BENCH_DEST").expect("set BTU_BENCH_DEST"));
    let gib: u64 = std::env::var("BTU_BENCH_GIB").ok().and_then(|s| s.parse().ok()).unwrap_or(2);
    let total = gib << 30;
    let _ = std::fs::remove_dir_all(&dest);

    // Old layout: every block its own chunk file, flushed one by one.
    let old = dest.join("chunks-layout");
    let mut repo = Repo::init(&old, Compression::Balanced).unwrap();
    let t = Instant::now();
    let mut buf = vec![0u8; BLOCK as usize];
    for i in 0..total / BLOCK {
        fill_block(i, &mut buf);
        repo.queue_chunk(ChunkId::of(&buf), buf.clone()).unwrap();
    }
    let written = repo.flush().unwrap();
    let old_secs = t.elapsed().as_secs_f64();
    println!(
        "one file per block: {gib} GiB in {old_secs:.1}s = {:.0} MB/s ({} MB written)",
        mbps(total, old_secs),
        written / 1_000_000
    );
    drop(repo);
    let _ = std::fs::remove_dir_all(&old);

    // Single image file.
    let new = dest.join("image-file");
    let mut repo = Repo::init(&new, Compression::Balanced).unwrap();
    let opts = ImageOptions {
        partition: PartitionInfo {
            mount: "B:\\".into(),
            size: total,
            ..Default::default()
        },
        total_bytes: total,
        block_size: BLOCK as u32,
        used_clusters_only: false,
        vss: false,
        taken_ns: None,
        ignore: Ignore::new(),
        excluded_files: 0,
        excluded_paths: Vec::new(),
        errors: Vec::new(),
    };
    let t = Instant::now();
    let (_, snap, st) =
        partition::image_reader(&mut repo, &mut Fake { len: total, pos: 0 }, None, &[], &opts, &mut |_| {})
            .unwrap();
    let new_secs = t.elapsed().as_secs_f64();
    println!(
        "single image file:  {gib} GiB in {new_secs:.1}s = {:.0} MB/s ({} MB written, {})",
        mbps(total, new_secs),
        st.bytes_stored / 1_000_000,
        snap.container().unwrap()
    );

    let t = Instant::now();
    let out = dest.join("restored.img");
    partition::restore_image_to_file(&repo, &snap, &out, false, &mut |_| {}).unwrap();
    let r_secs = t.elapsed().as_secs_f64();
    println!("restore to .img:    {gib} GiB in {r_secs:.1}s = {:.0} MB/s", mbps(total, r_secs));
    drop(repo);
    let _ = std::fs::remove_dir_all(&dest);
}

/// A partition backup against its verify (read the source again while
/// reading back what the backup wrote), full and incremental. Same
/// environment variables as above.
#[test]
#[ignore]
fn backup_verify_speed() {
    use btu_core::archive::Archive;
    let dest = PathBuf::from(std::env::var("BTU_BENCH_DEST").expect("set BTU_BENCH_DEST"));
    let gib: u64 = std::env::var("BTU_BENCH_GIB").ok().and_then(|s| s.parse().ok()).unwrap_or(2);
    let total = gib << 30;
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let opts = ImageOptions {
        partition: PartitionInfo {
            mount: "B:\\".into(),
            size: total,
            ..Default::default()
        },
        total_bytes: total,
        block_size: BLOCK as u32,
        used_clusters_only: false,
        vss: true,
        taken_ns: None,
        ignore: Ignore::new(),
        excluded_files: 0,
        excluded_paths: Vec::new(),
        errors: Vec::new(),
    };
    let mut a = Archive::open_for_backup(&dest.join("B.btu")).unwrap();
    for full in [true, false] {
        let t = Instant::now();
        let (v, _) = a
            .backup(&mut Fake { len: total, pos: 0 }, None, &[], &opts, Compression::DEFAULT, full, &mut |_| {})
            .unwrap();
        let b_secs = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let a = &a;
        let (c, r) = std::thread::scope(|s| {
            let r = s.spawn(|| a.reread_version(v.id, true, &mut |_, _| {}).unwrap());
            let c = a
                .compare_part(v.id, 0, &mut Fake { len: total, pos: 0 }, None, &[], &opts, &mut |_, _| {})
                .unwrap();
            (c, r.join().unwrap())
        });
        let v_secs = t.elapsed().as_secs_f64();
        assert!(c.ok() && r.ok());
        println!(
            "{}: backup {b_secs:.1}s, verify {v_secs:.1}s ({:.2}x; {} MB read back)",
            if full { "full" } else { "incremental" },
            v_secs / b_secs,
            r.bytes / 1_000_000
        );
    }
    drop(a);
    let _ = std::fs::remove_dir_all(&dest);
}

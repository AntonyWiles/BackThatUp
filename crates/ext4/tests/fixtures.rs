//! Checks against real images made by mkfs/e2fsprogs, described by
//! `.work/vdisk/fixtures/manifest.json` (every file's type, size, mode,
//! owner, mtime, link count, allocated sectors, sha256, symlink target and
//! inode; per image the block counts). Skipped when the fixtures are not
//! there (CI has none).

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use btu_ext4::{Device, Fs, Kind};
use serde_json::Value;

fn fixtures() -> Option<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.work/vdisk/fixtures");
    if dir.join("READY").exists() {
        Some(dir)
    } else {
        eprintln!("skipping: no fixtures in {}", dir.display());
        None
    }
}

fn manifest(dir: &std::path::Path) -> serde_json::Map<String, Value> {
    let text = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
    match serde_json::from_str(&text).unwrap() {
        Value::Object(m) => m,
        _ => panic!("manifest is not an object"),
    }
}

struct FileDev {
    f: File,
    size: u64,
}

impl FileDev {
    fn open(p: &std::path::Path) -> FileDev {
        let f = File::open(p).unwrap();
        let size = f.metadata().unwrap().len();
        FileDev { f, size }
    }
}

impl Device for FileDev {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.f.seek(SeekFrom::Start(offset))?;
        self.f.read_exact(buf)
    }
}

/// Corrupts small (metadata-sized) reads: about one byte in `rate` is
/// flipped, chosen by a hash of its offset, so the same byte always reads
/// the same way.
struct Corrupt {
    inner: FileDev,
    seed: u64,
    rate: u64,
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

impl Device for Corrupt {
    fn size(&self) -> u64 {
        self.inner.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_at(offset, buf)?;
        if buf.len() <= 65536 {
            for (i, b) in buf.iter_mut().enumerate() {
                let h = mix((offset + i as u64) ^ self.seed);
                if h.is_multiple_of(self.rate) {
                    *b ^= (h >> 32) as u8 | 1;
                }
            }
        }
        Ok(())
    }
}

/// Every path under the root: path → inode. Cycles are not followed.
fn walk(fs: &mut Fs, strict: bool) -> BTreeMap<Vec<u8>, (u32, Kind)> {
    let mut out = BTreeMap::new();
    out.insert(b"/".to_vec(), (Fs::ROOT, Kind::Dir));
    let mut seen = HashSet::new();
    let mut stack = vec![(b"".to_vec(), Fs::ROOT)];
    while let Some((path, ino)) = stack.pop() {
        if !seen.insert(ino) || out.len() > 100_000 {
            continue;
        }
        let entries = match fs.read_dir(ino) {
            Ok(e) => e,
            Err(e) if !strict => {
                let _ = e.to_string();
                continue;
            }
            Err(e) => panic!("read_dir {}: {e}", String::from_utf8_lossy(&path)),
        };
        for e in entries {
            let mut p = path.clone();
            p.push(b'/');
            p.extend_from_slice(&e.name);
            if e.kind == Kind::Dir {
                stack.push((p.clone(), e.ino));
            }
            out.insert(p, (e.ino, e.kind));
        }
    }
    out
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::File => "file",
        Kind::Dir => "dir",
        Kind::Symlink => "symlink",
        Kind::CharDev => "chardev",
        Kind::BlockDev => "blockdev",
        Kind::Fifo => "fifo",
        Kind::Socket => "socket",
        Kind::Unknown => "unknown",
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn read_all(fs: &mut Fs, ino: u32, size: u64) -> Vec<u8> {
    let mut data = Vec::with_capacity(size as usize);
    let mut buf = vec![0u8; 4 << 20];
    loop {
        let n = fs.read(ino, data.len() as u64, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    data
}

fn check_image(dir: &std::path::Path, name: &str, m: &Value) {
    let mut fs = Fs::open(Box::new(FileDev::open(&dir.join(name)))).unwrap();
    let u = |k: &str| m[k].as_u64().unwrap_or_else(|| panic!("{name}: manifest has no {k}"));
    assert_eq!(fs.block_size() as u64, u("block_size"), "{name}");
    assert_eq!(fs.total_blocks(), u("block_count"), "{name}");
    assert_eq!(fs.label(), m["label"].as_str().unwrap(), "{name}");
    let uuid = m["uuid"].as_str().unwrap().replace('-', "");
    assert_eq!(hex(&fs.uuid()), uuid, "{name}");
    let dirty = m.get("before_replay").is_some();
    if dirty {
        let n = fs.replayed().expect("dirty image needs replay");
        assert!(n > 0, "{name}: no transactions replayed");
        eprintln!("{name}: replayed {n} transactions");
    }

    // Allocation: the bitmaps must agree with e2fsck's count.
    let bits = fs.used_blocks().unwrap();
    let used: u64 = bits.iter().map(|w| u64::from(w.count_ones())).sum();
    assert_eq!(used, u("used_blocks"), "{name}: used_blocks popcount");
    assert_eq!(used, u("block_count") - u("free_blocks"), "{name}");
    assert_eq!(fs.free_blocks(), u("free_blocks"), "{name}: free count");

    // The tree: exactly the manifest's paths.
    let tree = walk(&mut fs, true);
    let entries = m["entries"].as_array().unwrap();
    let want: BTreeMap<Vec<u8>, &Value> =
        entries.iter().map(|e| (e["path"].as_str().unwrap().as_bytes().to_vec(), e)).collect();
    let got_paths: Vec<&Vec<u8>> = tree.keys().collect();
    let want_paths: Vec<&Vec<u8>> = want.keys().collect();
    if got_paths != want_paths {
        let g: HashSet<_> = got_paths.iter().collect();
        let w: HashSet<_> = want_paths.iter().collect();
        let extra: Vec<_> = g.difference(&w).map(|p| String::from_utf8_lossy(p).into_owned()).collect();
        let missing: Vec<_> = w.difference(&g).map(|p| String::from_utf8_lossy(p).into_owned()).collect();
        panic!("{name}: paths differ; extra {extra:?}, missing {missing:?}");
    }

    for (path, e) in &want {
        let p = String::from_utf8_lossy(path);
        let (ino, dkind) = tree[path];
        let s = fs.stat(ino).unwrap();
        let ctx = format!("{name}:{p}");
        assert_eq!(u64::from(ino), e["inode"].as_u64().unwrap(), "{ctx} inode");
        assert_eq!(kind_name(s.kind), e["type"].as_str().unwrap(), "{ctx} type");
        assert_eq!(dkind, s.kind, "{ctx} dirent type");
        assert_eq!(u64::from(s.mode & 0o7777), e["mode"].as_u64().unwrap(), "{ctx} mode");
        assert_eq!(u64::from(s.uid), e["uid"].as_u64().unwrap(), "{ctx} uid");
        assert_eq!(u64::from(s.gid), e["gid"].as_u64().unwrap(), "{ctx} gid");
        assert_eq!(s.size, e["size"].as_u64().unwrap(), "{ctx} size");
        assert_eq!(s.mtime_ns, e["mtime_ns"].as_i64().unwrap(), "{ctx} mtime");
        assert_eq!(u64::from(s.links), e["nlink"].as_u64().unwrap(), "{ctx} nlink");
        assert_eq!(s.blocks, e["blocks512"].as_u64().unwrap(), "{ctx} blocks");
        assert_eq!(fs.lookup(&p).unwrap(), Some(ino), "{ctx} lookup");
        match s.kind {
            Kind::File => {
                let data = read_all(&mut fs, ino, s.size);
                assert_eq!(data.len() as u64, s.size, "{ctx} read length");
                assert_eq!(hex(&sha256(&data)), e["sha256"].as_str().unwrap(), "{ctx} sha256");
                // The file's blocks on the device add up to its allocation.
                let ranges = fs.file_ranges(ino).unwrap();
                let bytes: u64 = ranges.iter().map(|r| r.1).sum();
                let inline = s.flags & 0x1000_0000 != 0;
                let want = if inline { 0 } else { s.blocks * 512 };
                assert_eq!(bytes, want, "{ctx} file_ranges");
                assert!(ranges.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0), "{ctx} ranges merged");
            }
            Kind::Symlink => {
                let t = fs.read_link(ino).unwrap();
                assert_eq!(t, e["target"].as_str().unwrap().as_bytes(), "{ctx} target");
            }
            _ => {}
        }
    }
    assert_eq!(fs.lookup("/does/not/exist").unwrap(), None);
    assert!(fs.read_dir(tree[&b"/big/20mb.bin".to_vec()].0).is_err());
    eprintln!("{name}: {} entries ok, {used} blocks used, warnings {:?}", want.len(), fs.warnings());
}

fn run_image(name: &str) {
    let Some(dir) = fixtures() else { return };
    let m = manifest(&dir);
    let v = m.get(name).unwrap_or_else(|| panic!("{name} not in manifest"));
    check_image(&dir, name, v);
}

#[test]
fn ext4_plain() {
    run_image("ext4-plain.img");
}
#[test]
fn ext4_nojournal_32bit() {
    run_image("ext4-nojournal-32bit.img");
}
#[test]
fn ext3() {
    run_image("ext3.img");
}
#[test]
fn ext2() {
    run_image("ext2.img");
}
#[test]
fn ext4_1k() {
    run_image("ext4-1k.img");
}
#[test]
fn ext4_inline() {
    run_image("ext4-inline.img");
}
#[test]
fn ext4_dirty_after_replay() {
    run_image("ext4-dirty.img");
}

#[test]
fn every_image_in_the_manifest_is_tested() {
    let Some(dir) = fixtures() else { return };
    let known = [
        "ext4-plain.img",
        "ext4-nojournal-32bit.img",
        "ext3.img",
        "ext2.img",
        "ext4-1k.img",
        "ext4-inline.img",
        "ext4-dirty.img",
    ];
    for k in manifest(&dir).keys() {
        assert!(known.contains(&k.as_str()), "untested fixture {k}");
    }
}

#[test]
fn probe_tells_ext_from_garbage() {
    let Some(dir) = fixtures() else { return };
    let mut d = FileDev::open(&dir.join("ext2.img"));
    assert!(Fs::probe(&mut d));
    let mut z = Corrupt { inner: FileDev::open(&dir.join("ext2.img")), seed: 0, rate: 1 };
    assert!(!Fs::probe(&mut z));
}

/// Flip random bytes in metadata and walk everything: errors are fine,
/// panics and hangs are not.
#[test]
fn corrupt_images_do_not_panic_or_hang() {
    let Some(dir) = fixtures() else { return };
    let images = ["ext4-1k.img", "ext2.img", "ext3.img", "ext4-inline.img", "ext4-dirty.img", "ext4-plain.img"];
    for (i, img) in images.iter().enumerate() {
        for seed in 0..6u64 {
            let path = dir.join(img);
            let (tx, rx) = mpsc::channel();
            let label = format!("{img} seed {seed}");
            std::thread::spawn(move || {
                let dev = Corrupt { inner: FileDev::open(&path), seed: seed * 7919 + i as u64, rate: 3000 };
                let mut fs = match Fs::open(Box::new(dev)) {
                    Ok(fs) => fs,
                    Err(e) => {
                        let _ = tx.send(format!("open failed: {e}"));
                        return;
                    }
                };
                let _ = fs.used_blocks();
                let tree = walk(&mut fs, false);
                let mut buf = vec![0u8; 65536];
                let mut errors = 0;
                for &(ino, _) in tree.values() {
                    let ok = fs.stat(ino).is_ok()
                        && fs.read(ino, 0, &mut buf).is_ok()
                        && fs.file_ranges(ino).is_ok();
                    let _ = fs.read_link(ino);
                    errors += usize::from(!ok);
                }
                let _ = tx.send(format!("{} paths, {errors} errors, {} warnings", tree.len(), fs.warnings().len()));
            });
            match rx.recv_timeout(Duration::from_secs(120)) {
                Ok(msg) => eprintln!("{label}: {msg}"),
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("{label}: hung"),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("{label}: panicked"),
            }
        }
    }
}

// ---- SHA-256, so the test needs no extra crate ----

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

#[test]
fn sha256_known_value() {
    assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

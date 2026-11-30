//! Windows check, part 1: build an exFAT volume from a synthetic Linux-like
//! tree (bad characters, case clashes, invalid UTF-8, long names, a 5000
//! entry directory, odd sizes, times out of range) and write it as a fixed
//! VHD (an MBR with one partition at 1 MiB holding the volume), plus what
//! Windows should show:
//!
//! - `check.vhd`: the disk.
//! - `expected.tsv`: one line per entry: path, `d`/`f`, size, SHA-256,
//!   write / creation / access time as .NET UTC ticks, read-only, hidden.
//! - `renamed.tsv`: the volume's renamed list: path, original bytes in hex.
//!
//! Part 2 is `windows_check.ps1` next to this file, run elevated: it
//! attaches the VHD read-only, runs chkdsk, and compares.
//!
//! ```text
//! cargo run -p btu-exfat --example windows_check -- C:\backthatup\.work\exfat
//! bash /c/backthatup/.work/elev/run.sh crates/exfat/examples/windows_check.ps1 900
//! ```

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};

use btu_exfat::{Node, Tree, Volume};

const SECTOR: u64 = 512;
/// The partition starts at 1 MiB.
const PART_LBA: u64 = 2048;

const T0: i64 = 1_700_000_000_123_450_000;

fn byte_at(id: u64, off: u64) -> u8 {
    let x = off.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ id.wrapping_mul(0xD1B5_4A32_D192_ED03);
    ((x >> 56) as u8) ^ (off as u8)
}

struct Synth {
    dirs: HashMap<u64, Vec<Node>>,
    next: u64,
}

impl Synth {
    fn add(&mut self, parent: u64, name: &[u8], dir: bool, size: u64) -> u64 {
        let id = self.next;
        self.next += 1;
        let t = T0 + id as i64 * 1_234_567_890;
        self.dirs.get_mut(&parent).expect("parent").push(Node {
            id,
            name: name.to_vec(),
            dir,
            size: if dir { 0 } else { size },
            mtime_ns: t,
            atime_ns: t + 7_654_321_000,
            crtime_ns: t - 86_400_000_000_000,
            read_only: false,
            hidden: false,
        });
        if dir {
            self.dirs.insert(id, Vec::new());
        }
        id
    }

    fn last(&mut self, parent: u64) -> &mut Node {
        self.dirs.get_mut(&parent).and_then(|d| d.last_mut()).expect("node")
    }
}

impl Tree for Synth {
    fn root(&self) -> u64 {
        1
    }
    fn list(&mut self, dir: u64) -> io::Result<Vec<Node>> {
        self.dirs.get(&dir).cloned().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such dir"))
    }
    fn read(&mut self, file: u64, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = byte_at(file, offset + i as u64);
        }
        Ok(())
    }
}

fn tree() -> Synth {
    let mut s = Synth { dirs: HashMap::from([(1, Vec::new())]), next: 2 };
    s.add(1, b"readme.txt", false, 17);
    s.add(1, b"empty", false, 0);
    s.add(1, b"Case.txt", false, 10);
    s.add(1, b"case.txt", false, 20);
    s.add(1, b"CASE.txt", false, 30);
    s.add(1, b"a:b?c*.txt", false, 40);
    s.add(1, b"trailing dot.", false, 50);
    s.add(1, b"trailing space ", false, 60);
    s.add(1, b"tab\tname", false, 70);
    s.add(1, b"caf\xE9.txt", false, 80);
    s.add(1, "日本語.txt".as_bytes(), false, 90);
    s.add(1, "emoji 😀.bin".as_bytes(), false, 5000);
    s.add(1, "Ärger".as_bytes(), false, 1);
    s.add(1, "ärger".as_bytes(), false, 2);
    s.add(1, b"aux.c", false, 3);
    s.add(1, b"nul", false, 4);
    s.add(1, format!("{}.txt", "long".repeat(75)).as_bytes(), false, 5);
    s.add(1, b".hidden-dotfile", false, 6);
    s.last(1).hidden = true;
    s.add(1, b"read-only", false, 7);
    s.last(1).read_only = true;
    s.add(1, b"from-1970", false, 8);
    let n = s.last(1);
    (n.mtime_ns, n.crtime_ns, n.atime_ns) = (0, -1_000_000_000_000_000_000, 5);
    s.add(1, b"from-2200", false, 9);
    let n = s.last(1);
    (n.mtime_ns, n.crtime_ns, n.atime_ns) = (7_258_118_400_000_000_000, i64::MAX, 7_258_118_400_000_000_000);
    let usr = s.add(1, b"usr", true, 0);
    let share = s.add(usr, b"share", true, 0);
    let doc = s.add(share, b"doc", true, 0);
    let pkg = s.add(doc, b"pkg", true, 0);
    s.add(pkg, b"copyright", false, 1234);
    s.add(pkg, b"changelog.gz", false, 54_321);
    s.add(usr, b"empty-dir", true, 0);
    let many = s.add(1, b"many", true, 0);
    for i in 0..5000u64 {
        s.add(many, format!("file-{i:04}.dat").as_bytes(), false, i % 5 * 300);
    }
    let odd = s.add(1, b"odd", true, 0);
    for (i, n) in [1u64, 4095, 4096, 4097, 1_000_003, (20 << 20) + 7, 33 << 20].iter().enumerate() {
        s.add(odd, format!("size-{i}").as_bytes(), false, *n);
    }
    s
}

/// The first MiB of the disk: an MBR with one exFAT partition (type 07h)
/// from 1 MiB, `sectors` long, then zeroes.
fn mbr(sectors: u64) -> Vec<u8> {
    let mut head = vec![0u8; (PART_LBA * SECTOR) as usize];
    head[440..444].copy_from_slice(b"btuX"); // disk signature
    let e = &mut head[446..462];
    e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS: use the LBAs
    e[4] = 0x07;
    e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    e[8..12].copy_from_slice(&(PART_LBA as u32).to_le_bytes());
    e[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
    head[510] = 0x55;
    head[511] = 0xAA;
    head
}

fn sha256(id: u64, size: u64) -> String {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut off = 0;
    while off < size {
        let n = (size - off).min(buf.len() as u64) as usize;
        for (i, b) in buf[..n].iter_mut().enumerate() {
            *b = byte_at(id, off + i as u64);
        }
        h.update(&buf[..n]);
        off += n as u64;
    }
    h.hex()
}

/// .NET ticks (100 ns since 0001-01-01) of what exFAT keeps of a time:
/// clamped to 1980..=2107, to 10 ms (`step` 1) or 2 s (`step` 200).
fn ticks(ns: i64, step: i64) -> i64 {
    const MIN: i64 = 315_532_800; // 1980-01-01
    const MAX: i64 = 4_354_819_199; // 2107-12-31 23:59:59
    let (s, f) = (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000));
    let (s, f) = if s < MIN {
        (MIN, 0)
    } else if s > MAX {
        (MAX, 999_999_999)
    } else {
        (s, f)
    };
    let cs = (s * 100 + f / 10_000_000) / step * step; // centiseconds
    cs * 100_000 + 621_355_968_000_000_000
}

fn main() -> io::Result<()> {
    let dir = std::env::args().nth(1).unwrap_or_else(|| r"C:\backthatup\.work\exfat".into());
    std::fs::create_dir_all(&dir)?;
    let vol = Volume::build(tree(), "BTU check", &mut |_| {})?;
    println!("volume {} bytes, {} entries, {} byte clusters", vol.size(), vol.entries(), vol.cluster_size());

    // Final names: the source's own unless the renamed list says otherwise.
    let renamed: HashMap<(String, Vec<u8>), String> = vol
        .renamed()
        .iter()
        .map(|(p, raw)| {
            let (parent, name) = p.rsplit_once('\\').unwrap_or(("", p));
            ((parent.to_owned(), raw.clone()), name.to_owned())
        })
        .collect();
    let mut rn = BufWriter::new(File::create(format!(r"{dir}\renamed.tsv"))?);
    for (p, raw) in vol.renamed() {
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        writeln!(rn, "{p}\t{hex}")?;
    }
    rn.flush()?;

    let mut src = tree();
    let mut ex = BufWriter::new(File::create(format!(r"{dir}\expected.tsv"))?);
    let mut todo = vec![(1u64, String::new())];
    while let Some((d, path)) = todo.pop() {
        for k in src.list(d)? {
            let name = renamed
                .get(&(path.clone(), k.name.clone()))
                .cloned()
                .unwrap_or_else(|| String::from_utf8(k.name.clone()).expect("unchanged names are UTF-8"));
            let p = if path.is_empty() { name } else { format!("{path}\\{name}") };
            let hash = if k.dir { "-".into() } else { sha256(k.id, k.size) };
            writeln!(
                ex,
                "{p}\t{}\t{}\t{hash}\t{}\t{}\t{}\t{}\t{}",
                if k.dir { "d" } else { "f" },
                k.size,
                ticks(k.mtime_ns, 1),
                ticks(k.crtime_ns, 1),
                ticks(k.atime_ns, 200),
                u8::from(k.read_only),
                u8::from(k.hidden)
            )?;
            if k.dir {
                todo.push((k.id, p));
            }
        }
    }
    ex.flush()?;

    // Disk: MBR and gap, the volume, then padding to a whole MiB.
    let mut vol = vol;
    let part = vol.size().div_ceil(SECTOR);
    let disk = (PART_LBA + part).next_multiple_of(PART_LBA) * SECTOR;
    let mut out = BufWriter::with_capacity(1 << 20, File::create(format!(r"{dir}\check.vhd"))?);
    out.write_all(&mbr(part))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0;
    while off < disk - PART_LBA * SECTOR {
        let n = (disk - PART_LBA * SECTOR - off).min(buf.len() as u64) as usize;
        vol.read_at(off, &mut buf[..n])?;
        out.write_all(&buf[..n])?;
        off += n as u64;
    }
    out.write_all(&vhd_footer(disk))?;
    out.flush()?;
    println!("wrote {dir}\\check.vhd ({} MiB)", disk >> 20);
    Ok(())
}

/// The 512-byte footer that makes a raw disk a fixed VHD.
fn vhd_footer(size: u64) -> [u8; 512] {
    let mut f = [0u8; 512];
    f[0..8].copy_from_slice(b"conectix");
    f[8..12].copy_from_slice(&2u32.to_be_bytes());
    f[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    f[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
    f[28..32].copy_from_slice(b"btu ");
    f[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    f[36..40].copy_from_slice(b"Wi2k");
    f[40..48].copy_from_slice(&size.to_be_bytes());
    f[48..56].copy_from_slice(&size.to_be_bytes());
    // CHS geometry, per the VHD spec.
    let total = (size / 512).min(65_535 * 16 * 255);
    let (mut spt, mut heads, mut cth);
    if total >= 65_535 * 16 * 63 {
        spt = 255;
        heads = 16;
        cth = total / spt;
    } else {
        spt = 17;
        cth = total / spt;
        heads = cth.div_ceil(1024);
        if heads < 4 {
            heads = 4;
        }
        if cth >= heads * 1024 || heads > 16 {
            spt = 31;
            heads = 16;
            cth = total / spt;
        }
        if cth >= heads * 1024 {
            spt = 63;
            heads = 16;
            cth = total / spt;
        }
    }
    let cyl = cth / heads;
    f[56..58].copy_from_slice(&(cyl as u16).to_be_bytes());
    f[58] = heads as u8;
    f[59] = spt as u8;
    f[60..64].copy_from_slice(&2u32.to_be_bytes()); // fixed
    f[68..84].copy_from_slice(b"btu-exfat-check!");
    let sum = f.iter().fold(0u32, |a, &b| a.wrapping_add(u32::from(b)));
    f[64..68].copy_from_slice(&(!sum).to_be_bytes());
    f
}

/// SHA-256, to compare with Get-FileHash.
struct Sha256 {
    h: [u32; 8],
    buf: Vec<u8>,
    len: u64,
}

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

impl Sha256 {
    fn new() -> Sha256 {
        Sha256 {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: Vec::with_capacity(64),
            len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        while !data.is_empty() {
            let take = (64 - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == 64 {
                let block: [u8; 64] = self.buf[..].try_into().expect("64 bytes");
                self.block(&block);
                self.buf.clear();
            }
        }
    }

    fn block(&mut self, b: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(b[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in self.h.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    fn hex(mut self) -> String {
        let bits = self.len * 8;
        self.update(&[0x80]);
        while self.buf.len() != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        self.h.iter().map(|x| format!("{x:08X}")).collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_known_value() {
        let mut h = super::Sha256::new();
        h.update(b"abc");
        assert_eq!(h.hex(), "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD");
    }
}

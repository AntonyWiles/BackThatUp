//! Disk files made by `qemu-img` (from `.tools\qemu`) read back exactly as
//! the raw image they were made from, and a VHDX log entry is applied.
//! Skipped when qemu-img isn't there.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btu_vdisk::{Disk, Fs, ReadAt};

fn qemu_img() -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"..\..\.tools\qemu\qemu-img.exe");
    p.exists().then_some(p)
}

fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("vdisk").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn ident(p: &Path) -> Result<PathBuf, String> {
    Ok(p.to_path_buf())
}

const SIZE: u64 = 96 << 20;

/// A raw disk: an MBR with two partitions, a fake ext superblock in the
/// second, and patterned data here and there with zero stretches between.
fn raw_image(path: &Path) -> Vec<u8> {
    let mut d = vec![0u8; SIZE as usize];
    // MBR: p1 at 1 MiB, 32 MiB, type 07; p2 at 40 MiB to the end, type 83.
    let mut put = |i: usize, ty: u8, lba: u32, n: u32| {
        let e = 446 + i * 16;
        d[e + 4] = ty;
        d[e + 8..e + 12].copy_from_slice(&lba.to_le_bytes());
        d[e + 12..e + 16].copy_from_slice(&n.to_le_bytes());
    };
    put(0, 0x07, 2048, 65536);
    put(1, 0x83, 81920, (SIZE / 512) as u32 - 81920);
    d[440..444].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    // Data: every other 3 MiB stretch, odd lengths, from a simple generator.
    let mut x = 0x9E37_79B9u32;
    for chunk in 1..30u64 {
        if chunk % 2 == 0 {
            continue;
        }
        let a = ((chunk * 3) << 20) as usize + 4096;
        let b = (a + (1 << 20) + 777).min(SIZE as usize);
        for v in &mut d[a..b] {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *v = x as u8;
        }
    }
    // After the data. p1: an NTFS boot sector's name; p2: an ext superblock magic and label.
    d[(1 << 20) + 3..(1 << 20) + 11].copy_from_slice(b"NTFS    ");
    let sb = (40 << 20) + 1024;
    d[sb + 56..sb + 58].copy_from_slice(&0xEF53u16.to_le_bytes());
    d[sb + 120..sb + 136].fill(0);
    d[sb + 120..sb + 125].copy_from_slice(b"guest");
    std::fs::write(path, &d).unwrap();
    d
}

fn check_same(disk: &Disk, raw: &[u8]) {
    assert_eq!(disk.size(), raw.len() as u64);
    // Whole thing in odd-sized pieces, so reads cross block boundaries.
    let mut buf = vec![0u8; 3 * 1024 * 1024 + 4096 + 512];
    let mut pos = 0u64;
    while pos < raw.len() as u64 {
        let n = (buf.len() as u64).min(raw.len() as u64 - pos) as usize;
        disk.read_at(pos, &mut buf[..n]).unwrap();
        assert!(buf[..n] == raw[pos as usize..pos as usize + n], "differs in {n} bytes at {pos}");
        pos += n as u64;
    }
    // Holes really are zero.
    for (a, b) in disk.holes().unwrap() {
        assert!(raw[a as usize..b as usize].iter().all(|&c| c == 0), "hole {a}..{b} isn't zero");
    }
}

fn convert(q: &Path, raw: &Path, out: &Path, fmt: &str, opts: &str) {
    let mut c = Command::new(q);
    c.args(["convert", "-f", "raw", "-O", fmt]);
    if !opts.is_empty() {
        c.args(["-o", opts]);
    }
    let st = c.arg(raw).arg(out).status().unwrap();
    assert!(st.success(), "qemu-img convert {fmt} {opts}");
}

#[test]
fn qemu_made_disks_read_back_exactly() {
    let Some(q) = qemu_img() else {
        eprintln!("qemu-img not found; skipped");
        return;
    };
    let d = dir("formats");
    let raw_path = d.join("disk.img");
    let raw = raw_image(&raw_path);
    let cases = [
        ("a.vhdx", "vhdx", "subformat=dynamic"),
        ("b.vhdx", "vhdx", "subformat=dynamic,block_size=1M"),
        ("c.vhdx", "vhdx", "subformat=fixed"),
        ("d.vhd", "vpc", "subformat=dynamic,force_size=on"),
        ("e.vhd", "vpc", "subformat=fixed,force_size=on"),
    ];
    for (name, fmt, opts) in cases {
        let p = d.join(name);
        convert(&q, &raw_path, &p, fmt, opts);
        let disk = Disk::open(&p, &ident).unwrap_or_else(|e| panic!("{name}: {e}"));
        check_same(&disk, &raw);
        let disk = Arc::new(disk);
        let l = btu_vdisk::parts::layout(disk.clone(), disk.sector_size()).unwrap();
        assert_eq!(l.style, "mbr", "{name}");
        assert_eq!(l.disk_id, "12345678");
        assert_eq!(l.parts.len(), 2);
        assert_eq!((l.parts[0].key.as_str(), l.parts[0].fs), ("p1", Fs::Ntfs));
        assert_eq!((l.parts[1].key.as_str(), l.parts[1].fs, l.parts[1].label.as_str()), ("p2", Fs::Ext, "guest"));
        assert_eq!(l.parts[1].start(&l), 40 << 20);
    }
    let _ = std::fs::remove_dir_all(&d);
}

fn crc32c(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
        }
    }
    !c
}

/// Write a log entry into a qemu-made VHDX that replaces a 4 KiB page of
/// payload, and point the current header at the log. The page then
/// reads back changed, though the file's payload itself is untouched.
#[test]
fn a_pending_vhdx_log_entry_is_applied() {
    let Some(q) = qemu_img() else {
        eprintln!("qemu-img not found; skipped");
        return;
    };
    let d = dir("log");
    let raw_path = d.join("disk.img");
    let raw = raw_image(&raw_path);
    let p = d.join("log.vhdx");
    convert(&q, &raw_path, &p, "vhdx", "subformat=dynamic,block_size=1M");

    // Find where disk offset 3 MiB + 4 KiB (patterned data) is in the file.
    let target_disk_off = (3u64 << 20) + 4096;
    let mut f = std::fs::read(&p).unwrap();
    let le32 = |b: &[u8], a: usize| u32::from_le_bytes(b[a..a + 4].try_into().unwrap());
    let le64 = |b: &[u8], a: usize| u64::from_le_bytes(b[a..a + 8].try_into().unwrap());
    // Current header: the one with the higher sequence number.
    let (h1, h2) = (64 << 10, 128 << 10);
    let hdr = if le64(&f, h1 + 8) >= le64(&f, h2 + 8) { h1 } else { h2 };
    let (log_len, log_off) = (u64::from(le32(&f, hdr + 68)), le64(&f, hdr + 72));
    // BAT from the region table.
    let rt = 192 << 10;
    let mut bat = 0;
    for i in 0..le32(&f, rt + 8) as usize {
        let e = rt + 16 + i * 32;
        if f[e..e + 4] == [0x66, 0x77, 0xC2, 0x2D] {
            bat = le64(&f, e + 16) as usize;
        }
    }
    assert!(bat > 0);
    let block = (target_disk_off >> 20) as usize; // 1 MiB blocks; chunk ratio 4096 for 512-byte sectors
    let entry = le64(&f, bat + 8 * (block + block / 4096));
    assert_eq!(entry & 7, 6, "block should be present");
    let file_off = (entry >> 20 << 20) + (target_disk_off & ((1 << 20) - 1));

    // Build the entry: header + one data descriptor, then one data sector.
    let log_guid = [0xAB_u8; 16];
    let seq: u64 = 0x1_0000_0005;
    let mut e = vec![0u8; 8192];
    e[0..4].copy_from_slice(b"loge");
    e[8..12].copy_from_slice(&8192u32.to_le_bytes());
    e[12..16].copy_from_slice(&0u32.to_le_bytes()); // tail: itself
    e[16..24].copy_from_slice(&seq.to_le_bytes());
    e[24..28].copy_from_slice(&1u32.to_le_bytes());
    e[32..48].copy_from_slice(&log_guid);
    e[48..56].copy_from_slice(&(f.len() as u64).to_le_bytes());
    e[56..64].copy_from_slice(&(f.len() as u64).to_le_bytes());
    let mut page = [0u8; 4096];
    for (i, b) in page.iter_mut().enumerate() {
        *b = (i * 7 + 3) as u8;
    }
    let desc = 64;
    e[desc..desc + 4].copy_from_slice(b"desc");
    e[desc + 4..desc + 8].copy_from_slice(&page[4092..]);
    e[desc + 8..desc + 16].copy_from_slice(&page[..8]);
    e[desc + 16..desc + 24].copy_from_slice(&file_off.to_le_bytes());
    e[desc + 24..desc + 32].copy_from_slice(&seq.to_le_bytes());
    let ds = 4096;
    e[ds..ds + 4].copy_from_slice(b"data");
    e[ds + 4..ds + 8].copy_from_slice(&((seq >> 32) as u32).to_le_bytes());
    e[ds + 8..ds + 4092].copy_from_slice(&page[8..4092]);
    e[ds + 4092..ds + 4096].copy_from_slice(&(seq as u32).to_le_bytes());
    let c = crc32c(&e);
    e[4..8].copy_from_slice(&c.to_le_bytes());
    assert!(log_len >= 8192);
    f[log_off as usize..log_off as usize + 8192].copy_from_slice(&e);
    // Header: set LogGuid, re-checksum.
    f[hdr + 48..hdr + 64].copy_from_slice(&log_guid);
    f[hdr + 4..hdr + 8].fill(0);
    let c = crc32c(&f[hdr..hdr + 4096]);
    f[hdr + 4..hdr + 8].copy_from_slice(&c.to_le_bytes());
    std::fs::write(&p, &f).unwrap();

    let disk = Disk::open(&p, &ident).unwrap();
    let mut got = vec![0u8; 4096];
    disk.read_at(target_disk_off, &mut got).unwrap();
    assert_eq!(&got[..], &page[..], "the logged page is what's read");
    let mut before = vec![0u8; 4096];
    disk.read_at(target_disk_off - 4096, &mut before).unwrap();
    assert_eq!(&before[..], &raw[target_disk_off as usize - 4096..target_disk_off as usize]);
    // The file itself is unchanged.
    assert_eq!(std::fs::read(&p).unwrap(), f);
    let _ = std::fs::remove_dir_all(&d);
}

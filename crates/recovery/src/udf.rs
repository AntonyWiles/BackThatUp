//! UDF 1.02 next to the ISO 9660 trees ("UDF bridge"), over the same file
//! data. Windows' UEFI CD loader (`cdboot.efi`) finds `\efi\boot\bootx64.efi`
//! through UDF; BIOS `bootmgr` reads ISO 9660 or UDF.
//!
//! Fixed places: volume recognition at sectors 20-22, the main volume
//! descriptor sequence at 32, the reserve at 48, the integrity descriptor
//! at 64, anchors at 256 and the last sector. The partition starts at 257
//! with the file set descriptor; everything after it (directories, file
//! entries, data) is inside the partition.

use super::iso::{Dir, Time};

pub const VRS: u32 = 20;
pub const MAIN_VDS: u32 = 32;
pub const RESERVE_VDS: u32 = 48;
pub const LVID: u32 = 64;
pub const ANCHOR: u32 = 256;
pub const PART_START: u32 = 257;
/// Sectors used from PART_START: file set descriptor and its terminator.
pub const FSD_SECTORS: u32 = 2;
/// Sectors in each volume descriptor sequence extent (UDF: at least 16).
const VDS_LEN: u32 = 16;

const BLOCK: usize = 2048;

/// A directory, flattened: names and where its parts go.
struct FlatDir {
    parent: usize,
    subdirs: Vec<(String, usize)>,
    files: Vec<(String, usize)>,
    fe: u32,
    data: u32,
    len: u32,
    unique: u64,
}

pub struct Plan {
    dirs: Vec<FlatDir>,
    /// File entry sector of each entry (by entry index).
    file_fe: Vec<u32>,
    file_unique: Vec<u64>,
}

fn flatten(root: &Dir) -> Vec<FlatDir> {
    fn go(d: &Dir, parent: usize, out: &mut Vec<FlatDir>) -> usize {
        let me = out.len();
        out.push(FlatDir {
            parent,
            subdirs: Vec::new(),
            files: d.files.iter().map(|(n, &i)| (n.clone(), i)).collect(),
            fe: 0,
            data: 0,
            len: 0,
            unique: 0,
        });
        for (n, s) in &d.dirs {
            let i = go(s, me, out);
            out[me].subdirs.push((n.clone(), i));
        }
        me
    }
    let mut out = Vec::new();
    go(root, 0, &mut out);
    out
}

/// OSTA compressed unicode: 8 bits a character when they all fit, else 16.
fn cs0(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.iter().all(|&u| u < 256) {
        let mut v = vec![8u8];
        v.extend(units.iter().map(|&u| u as u8));
        v.truncate(255);
        v
    } else {
        let mut v = vec![16u8];
        v.extend(units.iter().flat_map(|u| u.to_be_bytes()));
        v.truncate(255);
        v
    }
}

fn fid_len(name: Option<&str>) -> usize {
    let l = name.map_or(0, |n| cs0(n).len());
    (38 + l).div_ceil(4) * 4
}

/// Lay out the UDF metadata from `*next` on: per directory a file entry
/// and its identifiers, per file a file entry.
pub fn plan(root: &Dir, entries: usize, next: &mut u32) -> Plan {
    let mut dirs = flatten(root);
    let mut unique = 16u64;
    let mut file_fe = vec![0u32; entries];
    let mut file_unique = vec![0u64; entries];
    for (i, d) in dirs.iter_mut().enumerate() {
        d.unique = if i == 0 { 0 } else { unique };
        if i != 0 {
            unique += 1;
        }
        d.fe = *next;
        *next += 1;
        let len: usize = fid_len(None)
            + d.subdirs.iter().map(|(n, _)| fid_len(Some(n))).sum::<usize>()
            + d.files.iter().map(|(n, _)| fid_len(Some(n))).sum::<usize>();
        d.len = len as u32;
        d.data = *next;
        *next += (len.div_ceil(BLOCK)) as u32;
        for &(_, f) in &d.files {
            file_fe[f] = *next;
            file_unique[f] = unique;
            unique += 1;
            *next += 1;
        }
    }
    Plan { dirs, file_fe, file_unique }
}

/// CRC-ITU-T (x^16 + x^12 + x^5 + 1), initial 0, as ECMA-167 uses.
fn crc(data: &[u8]) -> u16 {
    let mut c: u16 = 0;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
        }
    }
    c
}

/// Fill in the 16-byte descriptor tag at the start of `d`.
fn tag(d: &mut [u8], id: u16, location: u32) {
    d[0..2].copy_from_slice(&id.to_le_bytes());
    d[2..4].copy_from_slice(&2u16.to_le_bytes());
    d[5] = 0;
    d[6..8].copy_from_slice(&1u16.to_le_bytes());
    let c = crc(&d[16..]);
    d[8..10].copy_from_slice(&c.to_le_bytes());
    let len = (d.len() - 16) as u16;
    d[10..12].copy_from_slice(&len.to_le_bytes());
    d[12..16].copy_from_slice(&location.to_le_bytes());
    let sum = d[0..16].iter().enumerate().filter(|(i, _)| *i != 4).fold(0u8, |s, (_, &b)| s.wrapping_add(b));
    d[4] = sum;
}

fn put16(d: &mut [u8], at: usize, v: u16) {
    d[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(d: &mut [u8], at: usize, v: u32) {
    d[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(d: &mut [u8], at: usize, v: u64) {
    d[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn timestamp(d: &mut [u8], at: usize, t: &Time) {
    put16(d, at, 0x1000); // local time, UTC offset 0
    put16(d, at + 2, t.year);
    d[at + 4] = t.month;
    d[at + 5] = t.day;
    d[at + 6] = t.hour;
    d[at + 7] = t.minute;
    d[at + 8] = t.second;
}

/// Entity identifier: `*OSTA UDF Compliant` and friends.
fn regid(d: &mut [u8], at: usize, id: &str, udf_suffix: bool) {
    d[at] = 0;
    let b = id.as_bytes();
    d[at + 1..at + 1 + b.len()].copy_from_slice(b);
    if udf_suffix {
        put16(d, at + 24, 0x0102);
    }
}

fn charspec(d: &mut [u8], at: usize) {
    d[at] = 0;
    let s = b"OSTA Compressed Unicode";
    d[at + 1..at + 1 + s.len()].copy_from_slice(s);
}

/// Fixed-length string: compressed unicode, its length in the last byte.
fn dstring(d: &mut [u8], at: usize, len: usize, s: &str) {
    let mut v = cs0(s);
    v.truncate(len - 1);
    d[at..at + v.len()].copy_from_slice(&v);
    d[at + len - 1] = v.len() as u8;
}

fn long_ad(d: &mut [u8], at: usize, len: u32, lbn: u32, unique: Option<u64>) {
    put32(d, at, len);
    put32(d, at + 4, lbn);
    put16(d, at + 8, 0);
    if let Some(u) = unique {
        // ADImpUse: flags (2 bytes) then the UDF unique id's low 32 bits.
        put32(d, at + 12, u as u32);
    }
}

fn file_entry(lbn: u32, dir: bool, links: u16, size: u64, extents: &[(u32, u32)], unique: u64, t: &Time) -> Vec<u8> {
    let ad = extents.len() * 8;
    let mut d = vec![0u8; 176 + ad];
    // ICB tag: strategy 4, one entry, file type 4 (directory) or 5 (file), short_ad.
    put16(&mut d, 20, 4);
    put16(&mut d, 24, 1);
    d[27] = if dir { 4 } else { 5 };
    put16(&mut d, 34, 0);
    put32(&mut d, 36, u32::MAX);
    put32(&mut d, 40, u32::MAX);
    put32(&mut d, 44, 0x14A5); // read and execute for everyone
    put16(&mut d, 48, links);
    put64(&mut d, 56, size);
    let blocks: u64 = extents.iter().map(|&(l, _)| (l as u64).div_ceil(BLOCK as u64)).sum();
    put64(&mut d, 64, blocks);
    timestamp(&mut d, 72, t);
    timestamp(&mut d, 84, t);
    timestamp(&mut d, 96, t);
    put32(&mut d, 108, 1);
    regid(&mut d, 128, "*BackThatUp", false);
    put64(&mut d, 160, unique);
    put32(&mut d, 172, ad as u32);
    for (i, &(len, pos)) in extents.iter().enumerate() {
        put32(&mut d, 176 + i * 8, len);
        put32(&mut d, 176 + i * 8 + 4, pos);
    }
    tag(&mut d, 261, lbn);
    d
}

fn fid(chars: u8, name: Option<&str>, icb: u32, unique: u64, tag_lbn: u32) -> Vec<u8> {
    let n = name.map(cs0).unwrap_or_default();
    let mut d = vec![0u8; fid_len(name)];
    put16(&mut d, 16, 1);
    d[18] = chars;
    d[19] = n.len() as u8;
    long_ad(&mut d, 20, BLOCK as u32, icb, Some(unique));
    put16(&mut d, 36, 0);
    d[38..38 + n.len()].copy_from_slice(&n);
    tag(&mut d, 257, tag_lbn);
    d
}

/// Extents of at most 1 GiB less a block, the most a short_ad holds.
fn extents(lbn: u32, size: u32) -> Vec<(u32, u32)> {
    const MAX: u32 = (1 << 30) - BLOCK as u32;
    let mut out = Vec::new();
    let (mut left, mut at) = (size, lbn);
    while left > 0 {
        let n = left.min(MAX);
        out.push((n, at));
        at += n.div_ceil(BLOCK as u32);
        left -= n;
    }
    out
}

/// Every UDF sector: (absolute sector, bytes). `files` gives each entry's
/// absolute data sector and size; `total` is the image's sector count.
pub fn blocks(p: &Plan, volume: &str, files: &[(u32, u32)], total: u32, t: &Time) -> Vec<(u32, Vec<u8>)> {
    let rel = |abs: u32| abs - PART_START;
    let part_len = total - 1 - PART_START;
    let mut out: Vec<(u32, Vec<u8>)> = Vec::new();

    // Volume recognition sequence.
    for (i, id) in [b"BEA01", b"NSR02", b"TEA01"].iter().enumerate() {
        let mut d = vec![0u8; BLOCK];
        d[1..6].copy_from_slice(*id);
        d[6] = 1;
        out.push((VRS + i as u32, d));
    }

    // Volume descriptor sequence, twice.
    for start in [MAIN_VDS, RESERVE_VDS] {
        let mut pvd = vec![0u8; 512];
        put32(&mut pvd, 16, 0);
        dstring(&mut pvd, 24, 32, volume);
        put16(&mut pvd, 56, 1);
        put16(&mut pvd, 58, 1);
        put16(&mut pvd, 60, 2);
        put16(&mut pvd, 62, 2);
        put32(&mut pvd, 64, 1);
        put32(&mut pvd, 68, 1);
        dstring(&mut pvd, 72, 128, &format!("{:08X}{volume}", total));
        charspec(&mut pvd, 200);
        charspec(&mut pvd, 264);
        regid(&mut pvd, 344, "", false);
        timestamp(&mut pvd, 376, t);
        regid(&mut pvd, 388, "*BackThatUp", false);
        tag(&mut pvd, 1, start);

        let mut iuvd = vec![0u8; 512];
        put32(&mut iuvd, 16, 1);
        regid(&mut iuvd, 20, "*UDF LV Info", true);
        charspec(&mut iuvd, 52);
        dstring(&mut iuvd, 116, 128, volume);
        regid(&mut iuvd, 352, "*BackThatUp", false);
        tag(&mut iuvd, 4, start + 1);

        let mut pd = vec![0u8; 512];
        put32(&mut pd, 16, 2);
        put16(&mut pd, 20, 1);
        put16(&mut pd, 22, 0);
        regid(&mut pd, 24, "+NSR02", false);
        put32(&mut pd, 184, 1); // read only
        put32(&mut pd, 188, PART_START);
        put32(&mut pd, 192, part_len);
        regid(&mut pd, 196, "*BackThatUp", false);
        tag(&mut pd, 5, start + 2);

        let mut lvd = vec![0u8; 446];
        put32(&mut lvd, 16, 3);
        charspec(&mut lvd, 20);
        dstring(&mut lvd, 84, 128, volume);
        put32(&mut lvd, 212, BLOCK as u32);
        regid(&mut lvd, 216, "*OSTA UDF Compliant", true);
        long_ad(&mut lvd, 248, BLOCK as u32, 0, None);
        put32(&mut lvd, 264, 6);
        put32(&mut lvd, 268, 1);
        regid(&mut lvd, 272, "*BackThatUp", false);
        put32(&mut lvd, 432, 2 * BLOCK as u32);
        put32(&mut lvd, 436, LVID);
        lvd[440] = 1;
        lvd[441] = 6;
        put16(&mut lvd, 442, 1);
        put16(&mut lvd, 444, 0);
        tag(&mut lvd, 6, start + 3);

        let mut usd = vec![0u8; 24];
        put32(&mut usd, 16, 4);
        tag(&mut usd, 7, start + 4);

        let mut td = vec![0u8; 512];
        tag(&mut td, 8, start + 5);

        for (i, d) in [pvd, iuvd, pd, lvd, usd, td].into_iter().enumerate() {
            out.push((start + i as u32, d));
        }
    }

    // Logical volume integrity: closed, with file and folder counts.
    let nfiles = files.len() as u32;
    let ndirs = p.dirs.len() as u32;
    let mut lvid = vec![0u8; 134];
    timestamp(&mut lvid, 16, t);
    put32(&mut lvid, 28, 1);
    let next_unique = 16 + nfiles as u64 + ndirs as u64;
    put64(&mut lvid, 40, next_unique);
    put32(&mut lvid, 72, 1);
    put32(&mut lvid, 76, 46);
    put32(&mut lvid, 80, 0);
    put32(&mut lvid, 84, part_len);
    regid(&mut lvid, 88, "*BackThatUp", false);
    put32(&mut lvid, 120, nfiles);
    put32(&mut lvid, 124, ndirs);
    put16(&mut lvid, 128, 0x0102);
    put16(&mut lvid, 130, 0x0102);
    put16(&mut lvid, 132, 0x0102);
    tag(&mut lvid, 9, LVID);
    out.push((LVID, lvid));
    let mut td = vec![0u8; 512];
    tag(&mut td, 8, LVID + 1);
    out.push((LVID + 1, td));

    // Anchors.
    for at in [ANCHOR, total - 1] {
        let mut a = vec![0u8; 512];
        put32(&mut a, 16, VDS_LEN * BLOCK as u32);
        put32(&mut a, 20, MAIN_VDS);
        put32(&mut a, 24, VDS_LEN * BLOCK as u32);
        put32(&mut a, 28, RESERVE_VDS);
        tag(&mut a, 2, at);
        out.push((at, a));
    }

    // File set descriptor and its terminator.
    let mut fsd = vec![0u8; 512];
    timestamp(&mut fsd, 16, t);
    put16(&mut fsd, 28, 3);
    put16(&mut fsd, 30, 3);
    put32(&mut fsd, 32, 1);
    put32(&mut fsd, 36, 1);
    charspec(&mut fsd, 48);
    dstring(&mut fsd, 112, 128, volume);
    charspec(&mut fsd, 240);
    dstring(&mut fsd, 304, 32, volume);
    long_ad(&mut fsd, 400, BLOCK as u32, rel(p.dirs[0].fe), None);
    regid(&mut fsd, 416, "*OSTA UDF Compliant", true);
    tag(&mut fsd, 256, 0);
    out.push((PART_START, fsd));
    let mut td = vec![0u8; 512];
    tag(&mut td, 8, 1);
    out.push((PART_START + 1, td));

    // Directories and files.
    for d in &p.dirs {
        let links = 1 + d.subdirs.len() as u16;
        out.push((d.fe, file_entry(rel(d.fe), true, links, d.len as u64, &extents(rel(d.data), d.len), d.unique, t)));
        let parent = &p.dirs[d.parent];
        let mut data: Vec<u8> = Vec::with_capacity(d.len as usize);
        let at = |data: &Vec<u8>| rel(d.data) + (data.len() / BLOCK) as u32;
        let f = fid(0x0A, None, rel(parent.fe), parent.unique, at(&data));
        data.extend(f);
        let mut kids: Vec<(&str, u8, u32, u64)> = Vec::new();
        for (n, i) in &d.subdirs {
            kids.push((n, 0x02, rel(p.dirs[*i].fe), p.dirs[*i].unique));
        }
        for (n, i) in &d.files {
            kids.push((n, 0x00, rel(p.file_fe[*i]), p.file_unique[*i]));
        }
        for (n, ch, icb, u) in kids {
            let f = fid(ch, Some(n), icb, u, at(&data));
            data.extend(f);
        }
        data.resize(d.len.div_ceil(BLOCK as u32) as usize * BLOCK, 0);
        for (i, chunk) in data.chunks(BLOCK).enumerate() {
            out.push((d.data + i as u32, chunk.to_vec()));
        }
        for (_, i) in &d.files {
            let (lba, size) = files[*i];
            let fe = p.file_fe[*i];
            out.push((fe, file_entry(rel(fe), false, 1, size as u64, &extents(rel(lba), size), p.file_unique[*i], t)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_ecma_167_example() {
        // ECMA-167 7.2.6: the CRC of bytes 0x70 0x6A 0x77 is 0x3299.
        assert_eq!(crc(&[0x70, 0x6A, 0x77]), 0x3299);
    }

    #[test]
    fn names_are_compressed_unicode() {
        assert_eq!(cs0("ab"), vec![8, b'a', b'b']);
        assert_eq!(cs0("é"), vec![8, 0xE9]);
        assert_eq!(cs0("☃"), vec![16, 0x26, 0x03]);
    }
}

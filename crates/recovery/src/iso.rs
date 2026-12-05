//! A small ISO 9660 writer: a primary volume (upper-case names) and a
//! Joliet volume (names as given) over the same file data, plus El Torito
//! boot entries for BIOS (no emulation) and UEFI (a FAT image).
//!
//! It covers what Windows boot media need: a few hundred files in a few
//! folders, each under 4 GiB.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;

use crate::udf;

pub const SECTOR: u64 = 2048;

/// Where a file's bytes come from.
pub enum Source {
    File(PathBuf),
    Data(Vec<u8>),
}

impl Source {
    fn len(&self) -> io::Result<u64> {
        match self {
            Source::File(p) => Ok(std::fs::metadata(p)?.len()),
            Source::Data(d) => Ok(d.len() as u64),
        }
    }
}

/// One file on the disc. `path` uses `/` between folders: `EFI/BOOT/BOOTX64.EFI`.
pub struct Entry {
    pub path: String,
    pub src: Source,
}

/// El Torito boot images.
#[derive(Default)]
pub struct Boot {
    /// BIOS no-emulation loader (`etfsboot.com`).
    pub bios: Option<Vec<u8>>,
    /// UEFI FAT image (`efisys.bin`).
    pub efi: Option<Vec<u8>>,
}

#[derive(Default)]
pub(crate) struct Dir {
    pub(crate) dirs: BTreeMap<String, Dir>,
    /// Name as given -> index into the entries.
    pub(crate) files: BTreeMap<String, usize>,
    // Filled in by the layout.
    number: [u16; 2],
    lba: [u32; 2],
    size: [u32; 2],
}

/// Name rules for the two trees.
#[derive(Clone, Copy, PartialEq)]
enum Tree {
    Primary,
    Joliet,
}

impl Tree {
    fn i(self) -> usize {
        self as usize
    }

    fn name(self, name: &str, file: bool) -> Vec<u8> {
        match self {
            Tree::Primary => {
                let mut s: String = name
                    .chars()
                    .map(|c| {
                        let c = c.to_ascii_uppercase();
                        if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                // One dot at most, in files only.
                if file {
                    if let Some(dot) = s.rfind('.') {
                        let (a, b) = s.split_at(dot);
                        s = format!("{}{}", a.replace('.', "_"), b);
                    }
                } else {
                    s = s.replace('.', "_");
                }
                s.truncate(30);
                if file {
                    s.push_str(";1");
                }
                s.into_bytes()
            }
            Tree::Joliet => {
                let mut units: Vec<u16> = name.encode_utf16().take(64).collect();
                if file {
                    units.extend(";1".encode_utf16());
                }
                units.iter().flat_map(|u| u.to_be_bytes()).collect()
            }
        }
    }
}

fn both16(v: u16) -> [u8; 4] {
    let (l, b) = (v.to_le_bytes(), v.to_be_bytes());
    [l[0], l[1], b[0], b[1]]
}

fn both32(v: u32) -> [u8; 8] {
    let (l, b) = (v.to_le_bytes(), v.to_be_bytes());
    [l[0], l[1], l[2], l[3], b[0], b[1], b[2], b[3]]
}

/// 7-byte directory record time.
fn rec_time(t: &Time) -> [u8; 7] {
    [
        (t.year - 1900) as u8,
        t.month,
        t.day,
        t.hour,
        t.minute,
        t.second,
        0,
    ]
}

/// 17-byte volume descriptor time.
fn vd_time(t: &Time) -> [u8; 17] {
    let s = format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}00",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    );
    let mut out = [0u8; 17];
    out[..16].copy_from_slice(s.as_bytes());
    out
}

#[derive(Clone, Copy)]
pub struct Time {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl Time {
    /// Now, UTC.
    pub fn now() -> Time {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let days = (secs / 86400) as i64;
        let rem = secs % 86400;
        // Civil from days (Howard Hinnant).
        let z = days + 719468;
        let era = z.div_euclid(146097);
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        Time {
            year: y as u16,
            month: m as u8,
            day: d as u8,
            hour: (rem / 3600) as u8,
            minute: (rem / 60 % 60) as u8,
            second: (rem % 60) as u8,
        }
    }
}

fn dir_record(name: &[u8], lba: u32, size: u32, dir: bool, t: &Time) -> Vec<u8> {
    let len = 33 + name.len() + (name.len() + 1) % 2;
    let mut r = Vec::with_capacity(len);
    r.push(len as u8);
    r.push(0);
    r.extend(both32(lba));
    r.extend(both32(size));
    r.extend(rec_time(t));
    r.push(if dir { 2 } else { 0 });
    r.push(0);
    r.push(0);
    r.extend(both16(1));
    r.push(name.len() as u8);
    r.extend(name);
    r.resize(len, 0);
    r
}

/// The records of one directory, in order: (name bytes, is dir, key).
enum Child<'a> {
    Dir(&'a Dir),
    File(usize),
}

fn children<'a>(d: &'a Dir, tree: Tree) -> Vec<(Vec<u8>, Child<'a>)> {
    let mut v: Vec<(Vec<u8>, Child)> = Vec::new();
    for (n, sub) in &d.dirs {
        v.push((tree.name(n, false), Child::Dir(sub)));
    }
    for (n, &i) in &d.files {
        v.push((tree.name(n, true), Child::File(i)));
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v.dedup_by(|a, b| a.0 == b.0);
    v
}

/// Bytes a directory's records take, records never crossing a sector.
fn dir_size(d: &Dir, tree: Tree) -> u32 {
    let mut lens = vec![34usize, 34];
    for (name, _) in children(d, tree) {
        lens.push(33 + name.len() + (name.len() + 1) % 2);
    }
    let mut used = 0usize;
    for l in lens {
        let s = SECTOR as usize;
        if used % s + l > s {
            used = used.div_ceil(s) * s;
        }
        used += l;
    }
    (used as u64).div_ceil(SECTOR) as u32 * SECTOR as u32
}

/// Directories breadth first, as the path table lists them: (dir, parent number).
fn by_level(root: &Dir, tree: Tree) -> Vec<(&Dir, u16, Vec<u8>)> {
    let mut out: Vec<(&Dir, u16, Vec<u8>)> = vec![(root, 1, vec![0])];
    let mut i = 0;
    while i < out.len() {
        let parent = (i + 1) as u16;
        let d = out[i].0;
        let mut subs: Vec<(Vec<u8>, &Dir)> = d
            .dirs
            .iter()
            .map(|(n, s)| (tree.name(n, false), s))
            .collect();
        subs.sort_by(|a, b| a.0.cmp(&b.0));
        for (n, s) in subs {
            out.push((s, parent, n));
        }
        i += 1;
    }
    out
}

fn assign_numbers(root: &mut Dir, tree: Tree) {
    // Numbers follow `by_level`; walk the same order mutably by path.
    let order: Vec<Vec<String>> = {
        let mut out: Vec<Vec<String>> = vec![vec![]];
        let mut i = 0;
        while i < out.len() {
            let mut d: &Dir = root;
            for p in &out[i] {
                d = &d.dirs[p];
            }
            let mut subs: Vec<(Vec<u8>, String)> = d
                .dirs
                .keys()
                .map(|n| (tree.name(n, false), n.clone()))
                .collect();
            subs.sort();
            for (_, n) in subs {
                let mut p = out[i].clone();
                p.push(n);
                out.push(p);
            }
            i += 1;
        }
        out
    };
    for (n, path) in order.iter().enumerate() {
        let mut d: &mut Dir = root;
        for p in path {
            d = d.dirs.get_mut(p).expect("dir");
        }
        d.number[tree.i()] = (n + 1) as u16;
    }
}

fn path_table(root: &Dir, tree: Tree, big_endian: bool) -> Vec<u8> {
    let mut t = Vec::new();
    for (d, parent, name) in by_level(root, tree) {
        t.push(name.len() as u8);
        t.push(0);
        let lba = d.lba[tree.i()];
        t.extend(if big_endian {
            lba.to_be_bytes()
        } else {
            lba.to_le_bytes()
        });
        t.extend(if big_endian {
            parent.to_be_bytes()
        } else {
            parent.to_le_bytes()
        });
        t.extend(&name);
        if name.len() % 2 == 1 {
            t.push(0);
        }
    }
    t
}

fn walk_mut(d: &mut Dir, f: &mut dyn FnMut(&mut Dir)) {
    f(d);
    for s in d.dirs.values_mut() {
        walk_mut(s, f);
    }
}

fn dir_bytes(d: &Dir, parent: &Dir, tree: Tree, files: &[(u32, u32)], t: &Time) -> Vec<u8> {
    let ti = tree.i();
    let mut recs = vec![
        dir_record(&[0], d.lba[ti], d.size[ti], true, t),
        dir_record(&[1], parent.lba[ti], parent.size[ti], true, t),
    ];
    for (name, c) in children(d, tree) {
        recs.push(match c {
            Child::Dir(s) => dir_record(&name, s.lba[ti], s.size[ti], true, t),
            Child::File(i) => dir_record(&name, files[i].0, files[i].1, false, t),
        });
    }
    let s = SECTOR as usize;
    let mut out = Vec::new();
    for r in recs {
        if out.len() % s + r.len() > s {
            out.resize(out.len().div_ceil(s) * s, 0);
        }
        out.extend(r);
    }
    out.resize(d.size[ti] as usize, 0);
    out
}

fn collect_dirs(
    d: &Dir,
    parent: &Dir,
    tree: Tree,
    files: &[(u32, u32)],
    t: &Time,
    order: &mut Vec<(u32, Vec<u8>)>,
) {
    order.push((d.lba[tree.i()], dir_bytes(d, parent, tree, files, t)));
    for s in d.dirs.values() {
        collect_dirs(s, d, tree, files, t, order);
    }
}

fn pad_str(s: &str, n: usize) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.truncate(n);
    v.resize(n, b' ');
    v
}

fn pad_ucs2(s: &str, n: usize) -> Vec<u8> {
    let mut v: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
    v.truncate(n & !1);
    while v.len() + 1 < n {
        v.extend([0, b' ']);
    }
    v.resize(n, 0);
    v
}

struct Layout {
    total: u32,
    pt_size: [u32; 2],
    pt_l: [u32; 2],
    pt_m: [u32; 2],
    catalog: u32,
    bios_lba: u32,
    efi_lba: u32,
}

/// Write the ISO. `progress` gets bytes written so far and the total.
pub fn write(
    out: &std::path::Path,
    volume: &str,
    entries: &[Entry],
    boot: &Boot,
    progress: &mut dyn FnMut(u64, u64),
) -> io::Result<()> {
    let t = Time::now();
    let mut root = Dir::default();
    let mut sizes = Vec::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        let len = e.src.len()?;
        if len >= u32::MAX as u64 {
            return Err(io::Error::other(format!("{} is 4 GiB or larger", e.path)));
        }
        sizes.push(len as u32);
        let parts: Vec<&str> = e.path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
        let Some((file, dirs)) = parts.split_last() else {
            return Err(io::Error::other(format!("bad path {:?}", e.path)));
        };
        let mut d = &mut root;
        for p in dirs {
            d = d.dirs.entry((*p).to_string()).or_default();
        }
        d.files.insert((*file).to_string(), i);
    }
    for tree in [Tree::Primary, Tree::Joliet] {
        assign_numbers(&mut root, tree);
        walk_mut(&mut root, &mut |d| d.size[tree.i()] = dir_size(d, tree));
    }

    // Sectors: 0-15 system area, 16 PVD, 17 boot record, 18 Joliet SVD,
    // 19 terminator, 20-22 UDF recognition, 23 boot catalog, UDF volume
    // descriptors (see udf.rs) up to the anchor at 256, the UDF partition
    // from 257: its file set, then path tables, directories, boot images
    // and files. The last sector is the second UDF anchor.
    let sectors = |bytes: u64| bytes.div_ceil(SECTOR) as u32;
    let mut lay = Layout { total: 0, pt_size: [0; 2], pt_l: [0; 2], pt_m: [0; 2], catalog: 23, bios_lba: 0, efi_lba: 0 };
    let mut next: u32 = udf::PART_START + udf::FSD_SECTORS;
    for tree in [Tree::Primary, Tree::Joliet] {
        let size = path_table(&root, tree, false).len() as u32;
        lay.pt_size[tree.i()] = size;
        lay.pt_l[tree.i()] = next;
        next += sectors(size as u64);
        lay.pt_m[tree.i()] = next;
        next += sectors(size as u64);
    }
    for tree in [Tree::Primary, Tree::Joliet] {
        walk_mut(&mut root, &mut |d| {
            d.lba[tree.i()] = next;
            next += d.size[tree.i()] / SECTOR as u32;
        });
    }
    let udf_plan = udf::plan(&root, entries.len(), &mut next);
    if let Some(b) = &boot.bios {
        lay.bios_lba = next;
        next += sectors(b.len() as u64);
    }
    if let Some(b) = &boot.efi {
        lay.efi_lba = next;
        next += sectors(b.len() as u64);
    }
    let mut files = Vec::with_capacity(entries.len());
    for &s in &sizes {
        files.push((next, s));
        next += sectors(s as u64).max(1);
    }
    lay.total = next + 1;

    // Everything but the file data, by sector.
    let mut blocks: Vec<(u32, Vec<u8>)> = Vec::new();
    blocks.push((16, volume_descriptor(Tree::Primary, volume, &root, &lay, &t)));
    blocks.push((17, boot_record(lay.catalog)));
    blocks.push((18, volume_descriptor(Tree::Joliet, volume, &root, &lay, &t)));
    let mut term = vec![255u8];
    term.extend(b"CD001\x01");
    blocks.push((19, term));
    blocks.push((lay.catalog, boot_catalog(boot, &lay)));
    for tree in [Tree::Primary, Tree::Joliet] {
        blocks.push((lay.pt_l[tree.i()], path_table(&root, tree, false)));
        blocks.push((lay.pt_m[tree.i()], path_table(&root, tree, true)));
        let mut order = Vec::new();
        collect_dirs(&root, &root, tree, &files, &t, &mut order);
        blocks.extend(order);
    }
    blocks.extend(udf::blocks(&udf_plan, volume, &files, lay.total, &t));
    if let Some(b) = &boot.bios {
        blocks.push((lay.bios_lba, b.clone()));
    }
    if let Some(b) = &boot.efi {
        blocks.push((lay.efi_lba, b.clone()));
    }
    for (i, e) in entries.iter().enumerate() {
        if let Source::Data(d) = &e.src {
            blocks.push((files[i].0, d.clone()));
        }
    }
    blocks.sort_by_key(|b| b.0);

    // File-backed entries, by sector, to stream between the blocks.
    let mut streamed: Vec<(u32, usize)> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.src, Source::File(_)))
        .map(|(i, _)| (files[i].0, i))
        .collect();
    streamed.sort();

    let f = File::create(out)?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    let total_bytes = lay.total as u64 * SECTOR;
    let mut at: u64 = 0; // bytes written
    let zeros = vec![0u8; SECTOR as usize];
    let skip_to = |w: &mut BufWriter<File>, at: &mut u64, lba: u32| -> io::Result<()> {
        let want = lba as u64 * SECTOR;
        if *at > want {
            return Err(io::Error::other(format!("sector {lba} laid out twice")));
        }
        while *at < want {
            let n = (want - *at).min(SECTOR);
            w.write_all(&zeros[..n as usize])?;
            *at += n;
        }
        Ok(())
    };
    let mut buf = vec![0u8; 1 << 20];
    let (mut bi, mut si) = (0, 0);
    loop {
        let nb = blocks.get(bi).map(|b| b.0);
        let ns = streamed.get(si).map(|s| s.0);
        let take_block = match (nb, ns) {
            (None, None) => break,
            (Some(b), Some(s)) => b <= s,
            (Some(_), None) => true,
            (None, Some(_)) => false,
        };
        if take_block {
            let (lba, data) = &blocks[bi];
            skip_to(&mut w, &mut at, *lba)?;
            w.write_all(data)?;
            at += data.len() as u64;
            bi += 1;
        } else {
            let (lba, i) = streamed[si];
            skip_to(&mut w, &mut at, lba)?;
            let Source::File(p) = &entries[i].src else { unreachable!() };
            let mut r = File::open(p)?;
            let mut left = sizes[i] as u64;
            while left > 0 {
                let chunk = left.min(buf.len() as u64) as usize;
                let n = r.read(&mut buf[..chunk])?;
                if n == 0 {
                    return Err(io::Error::other(format!("{} got shorter while being read", p.display())));
                }
                w.write_all(&buf[..n])?;
                left -= n as u64;
                at += n as u64;
                progress(at, total_bytes);
            }
            si += 1;
        }
    }
    skip_to(&mut w, &mut at, lay.total)?;
    w.flush()?;
    progress(at, total_bytes);
    if at != total_bytes {
        return Err(io::Error::other(format!("wrote {at} bytes, laid out {total_bytes}")));
    }
    Ok(())
}

fn volume_descriptor(tree: Tree, volume: &str, root: &Dir, lay: &Layout, t: &Time) -> Vec<u8> {
    let ti = tree.i();
    let mut v = vec![0u8; SECTOR as usize];
    v[0] = if tree == Tree::Primary { 1 } else { 2 };
    v[1..6].copy_from_slice(b"CD001");
    v[6] = 1;
    let text = |s: &str, n: usize| {
        if tree == Tree::Primary {
            pad_str(s, n)
        } else {
            pad_ucs2(s, n)
        }
    };
    v[8..40].copy_from_slice(&text("", 32));
    let vol_id: String = if tree == Tree::Primary {
        volume
            .to_ascii_uppercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    } else {
        volume.to_string()
    };
    v[40..72].copy_from_slice(&text(&vol_id, 32));
    v[80..88].copy_from_slice(&both32(lay.total));
    if tree == Tree::Joliet {
        v[88..91].copy_from_slice(b"%/E");
    }
    v[120..124].copy_from_slice(&both16(1));
    v[124..128].copy_from_slice(&both16(1));
    v[128..132].copy_from_slice(&both16(SECTOR as u16));
    v[132..140].copy_from_slice(&both32(lay.pt_size[ti]));
    v[140..144].copy_from_slice(&lay.pt_l[ti].to_le_bytes());
    v[148..152].copy_from_slice(&lay.pt_m[ti].to_be_bytes());
    v[156..190].copy_from_slice(&dir_record(&[0], root.lba[ti], root.size[ti], true, t));
    v[190..318].copy_from_slice(&text("", 128));
    v[318..446].copy_from_slice(&text("", 128));
    v[446..574].copy_from_slice(&text("", 128));
    v[574..702].copy_from_slice(&text("BACKTHATUP", 128));
    v[702..739].copy_from_slice(&text("", 37));
    v[739..776].copy_from_slice(&text("", 37));
    v[776..813].copy_from_slice(&text("", 37));
    v[813..830].copy_from_slice(&vd_time(t));
    v[830..847].copy_from_slice(&vd_time(t));
    let mut never = [b'0'; 17];
    never[16] = 0;
    v[847..864].copy_from_slice(&never);
    v[864..881].copy_from_slice(&vd_time(t));
    v[881] = 1;
    v
}

fn boot_record(catalog: u32) -> Vec<u8> {
    let mut v = vec![0u8; SECTOR as usize];
    v[0] = 0;
    v[1..6].copy_from_slice(b"CD001");
    v[6] = 1;
    v[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    v[71..75].copy_from_slice(&catalog.to_le_bytes());
    v
}

/// `count`: 512-byte sectors the firmware loads.
fn boot_entry(lba: u32, count: u16) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0] = 0x88; // bootable
    e[1] = 0; // no emulation
    e[6..8].copy_from_slice(&count.to_le_bytes());
    e[8..12].copy_from_slice(&lba.to_le_bytes());
    e
}

fn bios_count(len: usize) -> u16 {
    len.div_ceil(512).min(u16::MAX as usize) as u16
}

/// The UEFI entry's sector count is 1, as on Microsoft's discs: UEFI
/// firmware sizes the FAT image from its own header, and some is only
/// tested against that layout.
const EFI_COUNT: u16 = 1;

fn boot_catalog(boot: &Boot, lay: &Layout) -> Vec<u8> {
    let mut c = Vec::with_capacity(128);
    // Validation entry; the first platform is BIOS when there is one.
    let mut val = [0u8; 32];
    val[0] = 1;
    val[1] = if boot.bios.is_some() { 0 } else { 0xEF };
    val[30] = 0x55;
    val[31] = 0xAA;
    let sum = val.chunks(2).fold(0u16, |s, w| {
        s.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
    });
    val[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    c.extend(val);
    match (&boot.bios, &boot.efi) {
        (Some(b), efi) => {
            c.extend(boot_entry(lay.bios_lba, bios_count(b.len())));
            if efi.is_some() {
                let mut h = [0u8; 32];
                h[0] = 0x91; // final section header
                h[1] = 0xEF;
                h[2..4].copy_from_slice(&1u16.to_le_bytes());
                c.extend(h);
                c.extend(boot_entry(lay.efi_lba, EFI_COUNT));
            }
        }
        (None, Some(_)) => c.extend(boot_entry(lay.efi_lba, EFI_COUNT)),
        (None, None) => {}
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32le(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// Read a directory tree back: path -> (lba, size) for files.
    fn read_tree(iso: &[u8], joliet: bool) -> BTreeMap<String, (u32, u32)> {
        let vd = &iso[(if joliet { 18 } else { 16 }) * 2048..][..2048];
        assert_eq!(&vd[1..6], b"CD001");
        let root = &vd[156..190];
        let mut out = BTreeMap::new();
        fn walk(
            iso: &[u8],
            lba: u32,
            size: u32,
            prefix: &str,
            joliet: bool,
            out: &mut BTreeMap<String, (u32, u32)>,
        ) {
            let data = &iso[lba as usize * 2048..][..size as usize];
            let mut i = 0;
            let mut n = 0;
            while i < data.len() {
                let len = data[i] as usize;
                if len == 0 {
                    i = (i / 2048 + 1) * 2048;
                    continue;
                }
                let r = &data[i..i + len];
                n += 1;
                let nl = r[32] as usize;
                let raw = &r[33..33 + nl];
                if n > 2 {
                    let name = if joliet {
                        let u: Vec<u16> = raw
                            .chunks(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect();
                        String::from_utf16(&u).unwrap()
                    } else {
                        String::from_utf8(raw.to_vec()).unwrap()
                    };
                    let name = name.trim_end_matches(";1").to_string();
                    let (l, s) = (u32le(r, 2), u32le(r, 10));
                    let p = format!("{prefix}{name}");
                    if r[25] & 2 != 0 {
                        walk(iso, l, s, &format!("{p}/"), joliet, out);
                    } else {
                        out.insert(p, (l, s));
                    }
                }
                i += len;
            }
        }
        walk(iso, u32le(root, 2), u32le(root, 10), "", joliet, &mut out);
        out
    }

    fn u16le(b: &[u8], at: usize) -> u16 {
        u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
    }

    /// Check a UDF descriptor's tag (id, checksum, CRC) and return it.
    fn udf_desc(iso: &[u8], abs: usize, id: u16) -> &[u8] {
        let d = &iso[abs * 2048..];
        assert_eq!(u16le(d, 0), id, "descriptor at sector {abs}");
        let sum = d[..16].iter().enumerate().filter(|(i, _)| *i != 4).fold(0u8, |s, (_, &b)| s.wrapping_add(b));
        assert_eq!(sum, d[4], "tag checksum at sector {abs}");
        let len = u16le(d, 10) as usize;
        let mut c: u16 = 0;
        for &b in &d[16..16 + len] {
            c ^= (b as u16) << 8;
            for _ in 0..8 {
                c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
            }
        }
        assert_eq!(c, u16le(d, 8), "CRC at sector {abs}");
        d
    }

    /// Read the UDF tree: path -> (absolute sector, size) of each file.
    fn read_udf(iso: &[u8]) -> BTreeMap<String, (u32, u32)> {
        assert_eq!(&iso[21 * 2048 + 1..21 * 2048 + 6], b"NSR02");
        let avdp = udf_desc(iso, 256, 2);
        let vds = u32le(avdp, 20) as usize;
        let mut part_start = 0;
        let mut fsd_lbn = 0;
        for i in 0..6 {
            let d = &iso[(vds + i) * 2048..];
            match u16le(d, 0) {
                5 => part_start = u32le(udf_desc(iso, vds + i, 5), 188) as usize,
                6 => fsd_lbn = u32le(udf_desc(iso, vds + i, 6), 252) as usize,
                8 => break,
                _ => {}
            }
        }
        let fsd = udf_desc(iso, part_start + fsd_lbn, 256);
        let root = u32le(fsd, 404) as usize;
        let mut out = BTreeMap::new();
        fn walk(iso: &[u8], ps: usize, fe_lbn: usize, prefix: &str, out: &mut BTreeMap<String, (u32, u32)>) {
            let fe = udf_desc(iso, ps + fe_lbn, 261);
            assert_eq!(fe[27], 4);
            let size = u32le(fe, 56) as usize;
            let pos = u32le(fe, 180) as usize;
            let data = &iso[(ps + pos) * 2048..][..size];
            let mut i = 0;
            while i < size {
                let f = &data[i..];
                assert_eq!(u16le(f, 0), 257);
                let ch = f[18];
                let l = f[19] as usize;
                let icb = u32le(f, 24) as usize;
                let name = &f[38..38 + l];
                if ch & 8 == 0 {
                    assert_eq!(name[0], 8);
                    let n = String::from_utf8(name[1..].to_vec()).unwrap();
                    if ch & 2 != 0 {
                        walk(iso, ps, icb, &format!("{prefix}{n}/"), out);
                    } else {
                        let fe = udf_desc(iso, ps + icb, 261);
                        assert_eq!(fe[27], 5);
                        let size = u32le(fe, 56);
                        let ad = u32le(fe, 172);
                        let lba = if ad > 0 { (ps + u32le(fe, 180) as usize) as u32 } else { 0 };
                        out.insert(format!("{prefix}{n}"), (lba, size));
                    }
                }
                i += (38 + l).div_ceil(4) * 4;
            }
        }
        walk(iso, part_start, root, "", &mut out);
        out
    }

    #[test]
    fn files_read_back_from_both_trees() {
        let dir = std::env::temp_dir().join(format!("btu-iso-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("big.bin"), &big).unwrap();
        let mut entries = vec![
            Entry {
                path: "bootmgr".into(),
                src: Source::Data(b"bm".to_vec()),
            },
            Entry {
                path: "EFI/Microsoft/Boot/BCD".into(),
                src: Source::Data(vec![7; 3000]),
            },
            Entry {
                path: "sources/boot.wim".into(),
                src: Source::File(dir.join("big.bin")),
            },
            Entry {
                path: "boot/fonts/segoe_slboot.ttf".into(),
                src: Source::Data(vec![]),
            },
        ];
        // Enough names to spread a directory over several sectors.
        for i in 0..120 {
            entries.push(Entry {
                path: format!("many/a long file name number {i}.txt"),
                src: Source::Data(vec![i as u8]),
            });
        }
        let boot = Boot {
            bios: Some(vec![0xB1; 4096]),
            efi: Some(vec![0xEF; 1474560]),
        };
        let iso = dir.join("t.iso");
        write(&iso, "BTU Recovery", &entries, &boot, &mut |_, _| {}).unwrap();
        let data = std::fs::read(&iso).unwrap();
        assert_eq!(data.len() % 2048, 0);

        let j = read_tree(&data, true);
        let p = read_tree(&data, false);
        assert_eq!(j.len(), entries.len());
        assert_eq!(p.len(), entries.len());
        let (l, s) = j["sources/boot.wim"];
        assert_eq!(&data[l as usize * 2048..][..s as usize], &big[..]);
        let (l, s) = p["SOURCES/BOOT.WIM"];
        assert_eq!(&data[l as usize * 2048..][..s as usize], &big[..]);
        assert_eq!(j["EFI/Microsoft/Boot/BCD"].1, 3000);
        assert!(p.contains_key("EFI/MICROSOFT/BOOT/BCD"));
        assert!(p.contains_key("BOOTMGR"));
        assert!(j.contains_key("many/a long file name number 119.txt"));
        let (l, _) = j["many/a long file name number 42.txt"];
        assert_eq!(data[l as usize * 2048], 42);

        // El Torito: boot record points at the catalog, entries at the images.
        let br = &data[17 * 2048..][..2048];
        assert_eq!(&br[7..30], b"EL TORITO SPECIFICATION");
        let cat = &data[u32le(br, 71) as usize * 2048..][..2048];
        assert_eq!(&cat[30..32], &[0x55, 0xAA]);
        let sum = cat[..32].chunks(2).fold(0u16, |s, w| {
            s.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
        });
        assert_eq!(sum, 0);
        assert_eq!(cat[32], 0x88);
        assert_eq!(u16::from_le_bytes([cat[38], cat[39]]), 8);
        assert_eq!(data[u32le(cat, 40) as usize * 2048], 0xB1);
        assert_eq!(cat[64], 0x91);
        assert_eq!(cat[65], 0xEF);
        assert_eq!(u16::from_le_bytes([cat[102], cat[103]]), 1);
        assert_eq!(data[u32le(cat, 104) as usize * 2048], 0xEF);

        // UDF: the same files, the same data.
        let u = read_udf(&data);
        assert_eq!(u.len(), entries.len());
        let (l, s) = u["sources/boot.wim"];
        assert_eq!(&data[l as usize * 2048..][..s as usize], &big[..]);
        assert_eq!(u["EFI/Microsoft/Boot/BCD"], j["EFI/Microsoft/Boot/BCD"]);
        assert_eq!(u["boot/fonts/segoe_slboot.ttf"].1, 0);
        assert!(u.contains_key("many/a long file name number 7.txt"));

        // Volume size matches the file.
        assert_eq!(u32le(&data[16 * 2048..], 80) as usize * 2048, data.len());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn primary_names_follow_iso_rules() {
        assert_eq!(Tree::Primary.name("boot.wim", true), b"BOOT.WIM;1");
        assert_eq!(
            Tree::Primary.name("bootmgr.efi.mui", true),
            b"BOOTMGR_EFI.MUI;1"
        );
        assert_eq!(Tree::Primary.name("en-US", false), b"EN_US");
    }
}

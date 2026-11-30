//! Whole-volume tests: build volumes from a synthetic tree and read them
//! back with a small, independent exFAT reader.

use std::collections::HashMap;

use super::*;

const T0: i64 = 1_700_000_000_000_000_000;

/// The byte at `off` of file `id`: computed, so huge files take no memory.
fn byte_at(id: u64, off: u64) -> u8 {
    let x = off.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ id.wrapping_mul(0xD1B5_4A32_D192_ED03);
    ((x >> 56) as u8) ^ (off as u8)
}

#[derive(Default)]
struct Synth {
    dirs: HashMap<u64, Vec<Node>>,
    next: u64,
}

impl Synth {
    fn new() -> Synth {
        let mut s = Synth { dirs: HashMap::new(), next: 2 };
        s.dirs.insert(1, Vec::new());
        s
    }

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
            atime_ns: t + 7_000_000_000,
            crtime_ns: t - 86_400_000_000_000,
            read_only: id.is_multiple_of(5),
            hidden: id.is_multiple_of(7),
        });
        if dir {
            self.dirs.insert(id, Vec::new());
        }
        id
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

/// The main test tree. `huge` adds a 5 GiB file.
fn sample(huge: bool) -> Synth {
    let mut s = Synth::new();
    s.add(1, b"hello.txt", false, 13);
    s.add(1, b"empty", false, 0);
    s.add(1, b"Case.txt", false, 100);
    s.add(1, b"case.txt", false, 200);
    s.add(1, b"a:b?.txt", false, 5);
    s.add(1, b"trail. ", false, 6);
    s.add(1, b"bad\xFFname", false, 7);
    s.add(1, "æ—¥æœ¬èªžãƒ•ã‚¡ã‚¤ãƒ«å.txt".as_bytes(), false, 4321);
    s.add(1, "emoji ðŸ˜€.bin".as_bytes(), false, 5000);
    s.add(1, format!("{}.log", "L".repeat(300)).as_bytes(), false, 3);
    s.add(1, b"aux.c", false, 1);
    let sub = s.add(1, b"sub", true, 0);
    let deeper = s.add(sub, b"deeper", true, 0);
    let deepest = s.add(deeper, b"deepest", true, 0);
    s.add(deepest, b"leaf.bin", false, 4097);
    s.add(sub, b"void", true, 0);
    s.add(sub, b"SUB-file", false, 12_345);
    let big = s.add(1, b"big", true, 0);
    for i in 0..5000u64 {
        s.add(big, format!("f{i}.dat").as_bytes(), false, i % 7 * 1000 + i % 3);
    }
    let odd = s.add(1, b"odd", true, 0);
    for (i, n) in [1u64, 4095, 4096, 4097, 8191, 65_536, 1_000_003].iter().enumerate() {
        s.add(odd, format!("o{i}").as_bytes(), false, *n);
    }
    if huge {
        s.add(1, b"huge.bin", false, (5 << 30) + 123);
    }
    s
}

// ---- a small exFAT reader, written from the spec, independent of the
// writer above ----

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

#[derive(Debug, Clone)]
struct Item {
    name: String,
    attr: u16,
    flags: u8,
    first: u32,
    len: u64,
    valid: u64,
    times: [u32; 3],
    ms10: [u8; 2],
}

struct Reader<'a, T: Tree> {
    v: &'a mut Volume<T>,
    cs: u64,
    heap: u64,
    count: u32,
    fat: Vec<u32>,
    owner: Vec<bool>,
}

impl<'a, T: Tree> Reader<'a, T> {
    fn get(&mut self, off: u64, len: usize) -> Vec<u8> {
        let mut b = vec![0u8; len];
        self.v.read_at(off, &mut b).unwrap();
        b
    }

    fn open(v: &'a mut Volume<T>) -> Reader<'a, T> {
        let mut b = vec![0u8; 24 * 512];
        v.read_at(0, &mut b).unwrap();
        assert_eq!(b[..12 * 512], b[12 * 512..], "backup boot region differs");
        let bs = &b[..512];
        assert_eq!(&bs[3..11], b"EXFAT   ");
        assert!(bs[11..64].iter().all(|&x| x == 0));
        assert_eq!(&bs[510..512], &[0x55, 0xAA]);
        for i in 1..=8 {
            assert_eq!(le32(&b, i * 512 + 508), 0xAA55_0000);
        }
        let mut c = 0u32;
        for (i, &x) in b[..11 * 512].iter().enumerate() {
            if i != 106 && i != 107 && i != 112 {
                c = (if c & 1 != 0 { 0x8000_0000 } else { 0 } + (c >> 1)).wrapping_add(u32::from(x));
            }
        }
        for i in 0..128 {
            assert_eq!(le32(&b, 11 * 512 + i * 4), c, "boot checksum");
        }
        assert_eq!(le64(bs, 72) * 512, v.size());
        let fat_off = u64::from(le32(bs, 80));
        let fat_len = u64::from(le32(bs, 84));
        let heap = u64::from(le32(bs, 88));
        let count = le32(bs, 92);
        assert!(fat_off >= 24);
        assert!(heap >= fat_off + fat_len);
        assert!(fat_len * 512 >= (u64::from(count) + 2) * 4);
        assert_eq!(le16(bs, 104), 0x0100);
        assert_eq!(le16(bs, 106), 0, "volume flags: clean");
        assert_eq!(bs[108], 9);
        assert!(bs[108] + bs[109] <= 25);
        assert_eq!(bs[110], 1);
        let cs = 512u64 << bs[109];
        assert!(heap + u64::from(count) * (cs / 512) <= le64(bs, 72));
        let mut fb = vec![0u8; (fat_len * 512) as usize];
        v.read_at(fat_off * 512, &mut fb).unwrap();
        let fat: Vec<u32> = fb.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
        assert_eq!(fat[0], 0xFFFF_FFF8);
        assert_eq!(fat[1], 0xFFFF_FFFF);
        Reader { v, cs, heap: heap * 512, count, fat, owner: vec![false; count as usize + 2] }
    }

    fn root_cluster(&mut self) -> u32 {
        le32(&self.get(0, 512), 96)
    }

    fn cluster_at(&self, c: u32) -> u64 {
        assert!(c >= 2 && c < self.count + 2, "cluster {c} out of range");
        self.heap + u64::from(c - 2) * self.cs
    }

    /// Follow a FAT chain; claims each cluster (no cluster twice).
    fn chain(&mut self, first: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut c = first;
        loop {
            assert!(c >= 2 && c < self.count + 2, "chain runs to {c:#x}");
            assert!(out.len() <= self.count as usize, "FAT loop");
            out.push(c);
            let n = self.fat[c as usize];
            if n == 0xFFFF_FFFF {
                break;
            }
            c = n;
        }
        out
    }

    fn claim(&mut self, clusters: &[u32]) {
        for &c in clusters {
            assert!(!self.owner[c as usize], "cluster {c} used twice");
            self.owner[c as usize] = true;
        }
    }

    /// The clusters of an allocation: contiguous if NoFatChain, else the
    /// chain. Either way the FAT must hold the matching chain.
    fn clusters(&mut self, first: u32, len: u64, no_fat_chain: bool) -> Vec<u32> {
        if first == 0 {
            assert_eq!(len, 0);
            return Vec::new();
        }
        let n = len.div_ceil(self.cs) as u32;
        let chain = self.chain(first);
        if no_fat_chain {
            let run: Vec<u32> = (first..first + n).collect();
            assert_eq!(chain, run, "FAT chain of a NoFatChain run");
        } else {
            assert_eq!(chain.len() as u32, n);
        }
        self.claim(&chain);
        chain
    }

    fn read_clusters(&mut self, cl: &[u32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(cl.len() * self.cs as usize);
        for &c in cl {
            let at = self.cluster_at(c);
            out.extend(self.get(at, self.cs as usize));
        }
        out
    }

    /// Parse a directory's bytes into its file entry sets; returns those and
    /// any (type, entry) of other primary entries.
    fn parse_dir(bytes: &[u8]) -> (Vec<Item>, Vec<[u8; 32]>) {
        let mut items = Vec::new();
        let mut other = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let e = &bytes[i..i + 32];
            match e[0] {
                0 => {
                    assert!(bytes[i..].iter().all(|&b| b == 0), "bytes after the end-of-directory entry");
                    break;
                }
                0x85 => {
                    let sc = usize::from(e[1]);
                    assert!((2..=18).contains(&sc));
                    let set = &bytes[i..i + 32 * (sc + 1)];
                    let mut c = 0u16;
                    for (j, &b) in set.iter().enumerate() {
                        if j != 2 && j != 3 {
                            c = (if c & 1 != 0 { 0x8000 } else { 0 } + (c >> 1)).wrapping_add(u16::from(b));
                        }
                    }
                    assert_eq!(le16(set, 2), c, "set checksum");
                    let s = &set[32..64];
                    assert_eq!(s[0], 0xC0);
                    let nl = usize::from(s[3]);
                    assert_eq!(sc - 1, nl.div_ceil(15));
                    let mut name = Vec::new();
                    for k in 0..sc - 1 {
                        let n = &set[64 + 32 * k..96 + 32 * k];
                        assert_eq!(n[0], 0xC1);
                        for u in 0..15 {
                            name.push(le16(n, 2 + 2 * u));
                        }
                    }
                    assert!(name[nl..].iter().all(|&u| u == 0));
                    name.truncate(nl);
                    let mut h = 0u16;
                    for &u in &name {
                        for b in upcase::upcase(u).to_le_bytes() {
                            h = (if h & 1 != 0 { 0x8000 } else { 0 } + (h >> 1)).wrapping_add(u16::from(b));
                        }
                    }
                    assert_eq!(le16(s, 4), h, "name hash");
                    assert_eq!(set[22..25], [0x80; 3], "UTC offsets");
                    assert!(set[20] < 200 && set[21] < 200);
                    items.push(Item {
                        name: String::from_utf16(&name).unwrap(),
                        attr: le16(set, 4),
                        flags: s[1],
                        first: le32(s, 20),
                        len: le64(s, 24),
                        valid: le64(s, 8),
                        times: [le32(set, 8), le32(set, 12), le32(set, 16)],
                        ms10: [set[20], set[21]],
                    });
                    i += 32 * (sc + 1);
                }
                t => {
                    assert!(t & 0x80 != 0 || t == 0x03, "unexpected entry type {t:#x}");
                    other.push(e.try_into().unwrap());
                    i += 32;
                }
            }
        }
        (items, other)
    }
}

/// What the reader found for one path.
struct Found {
    item: Item,
    clusters: Vec<u32>,
}

/// Walk the whole volume; check all structures; return every entry by path.
fn walk<T: Tree>(r: &mut Reader<'_, T>) -> (HashMap<String, Found>, String) {
    let root = r.root_cluster();
    let rc = r.chain(root);
    r.claim(&rc);
    let bytes = r.read_clusters(&rc);
    let (items, other) = Reader::<T>::parse_dir(&bytes);
    let label = other.iter().find(|e| e[0] == 0x83 || e[0] == 0x03).expect("label entry");
    let label: Vec<u16> = (0..usize::from(label[1])).map(|i| le16(label, 2 + 2 * i)).collect();
    let bm = other.iter().find(|e| e[0] == 0x81).expect("bitmap entry");
    let up = other.iter().find(|e| e[0] == 0x82).expect("up-case entry");
    // Up-case table: the recommended one, checksum recorded.
    let ul = le64(up, 24);
    let uc = r.clusters(le32(up, 20), ul, false);
    let table = r.read_clusters(&uc);
    let mut c = 0u32;
    for &b in &table[..ul as usize] {
        c = c.rotate_right(1).wrapping_add(u32::from(b));
    }
    assert_eq!(c, le32(up, 4));
    assert_eq!(c, 0xE619_D30D);
    let bl = le64(bm, 24);
    assert_eq!(bl, u64::from(r.count).div_ceil(8));
    let bc = r.clusters(le32(bm, 20), bl, false);
    let bitmap = r.read_clusters(&bc);

    let mut found = HashMap::new();
    let mut todo = vec![(String::new(), items)];
    while let Some((path, items)) = todo.pop() {
        for it in items {
            let p = if path.is_empty() { it.name.clone() } else { format!("{path}\\{}", it.name) };
            let nfc = it.flags & 0x02 != 0;
            assert!(it.flags & 0x01 != 0, "{p}: AllocationPossible");
            let cl = r.clusters(it.first, it.len, nfc);
            if it.attr & 0x10 != 0 {
                assert!(it.len > 0 && it.len.is_multiple_of(r.cs) && it.len <= 256 << 20, "{p}: dir size");
                assert_eq!(it.valid, it.len);
                let bytes = r.read_clusters(&cl);
                let (kids, other) = Reader::<T>::parse_dir(&bytes);
                assert!(other.is_empty(), "{p}: odd entries");
                todo.push((p.clone(), kids));
            } else {
                assert_eq!(it.valid, it.len);
            }
            assert!(found.insert(p, Found { item: it, clusters: cl }).is_none());
        }
    }
    // Bitmap: exactly the claimed clusters.
    for c in 2..r.count + 2 {
        let i = (c - 2) as usize;
        let bit = bitmap[i / 8] >> (i % 8) & 1 == 1;
        assert_eq!(bit, r.owner[c as usize], "bitmap bit of cluster {c}");
        if !bit {
            assert_eq!(r.fat[c as usize], 0, "FAT entry of free cluster {c}");
        }
    }
    (found, String::from_utf16(&label).unwrap())
}

/// Compare the volume's tree against the source, using the crate's own
/// naming (whose rules are tested on their own) for the expected names.
fn compare<T: Tree>(r: &mut Reader<'_, T>, s: &Synth, found: &HashMap<String, Found>) -> usize {
    let mut n = 0;
    let mut todo = vec![(1u64, String::new())];
    while let Some((dir, path)) = todo.pop() {
        let kids = &s.dirs[&dir];
        let finals = names::assign(kids.iter().map(|k| k.name.as_slice()));
        for (k, name) in kids.iter().zip(finals) {
            let p = if path.is_empty() { name.clone() } else { format!("{path}\\{name}") };
            let f = found.get(&p).unwrap_or_else(|| panic!("{p} missing"));
            n += 1;
            assert_eq!(f.item.attr & 0x10 != 0, k.dir, "{p}");
            assert_eq!(f.item.attr & 0x01 != 0, k.read_only, "{p}");
            assert_eq!(f.item.attr & 0x02 != 0, k.hidden, "{p}");
            let (c, m, a) = (time::stamp(k.crtime_ns), time::stamp(k.mtime_ns), time::stamp(k.atime_ns));
            assert_eq!(f.item.times, [c.packed, m.packed, a.packed], "{p}");
            assert_eq!(f.item.ms10, [c.ms10, m.ms10], "{p}");
            assert_eq!(time::unstamp(m), k.mtime_ns / 10_000_000 * 10_000_000, "{p}");
            if k.dir {
                todo.push((k.id, p));
                continue;
            }
            assert_eq!(f.item.len, k.size, "{p}");
            check_file(r, &p, k.id, k.size, &f.clusters);
        }
    }
    assert_eq!(n, found.len(), "extra entries on the volume");
    n
}

fn check_file<T: Tree>(r: &mut Reader<'_, T>, p: &str, id: u64, size: u64, cl: &[u32]) {
    // Whole small files; samples of big ones (start, 4 GiB edge, end).
    let mut ranges = vec![(0u64, size.min(1 << 20))];
    if size > 1 << 20 {
        if size > (4 << 30) + 4096 {
            ranges.push(((4 << 30) - 5000, 10_000));
        }
        ranges.push((size - (1 << 20).min(size), (1 << 20).min(size)));
    }
    let first = cl.first().copied().unwrap_or(0);
    for (off, len) in ranges {
        if len == 0 {
            continue;
        }
        let at = r.cluster_at(first) + off;
        let got = r.get(at, len as usize);
        for (i, &b) in got.iter().enumerate() {
            assert_eq!(b, byte_at(id, off + i as u64), "{p} byte {}", off + i as u64);
        }
    }
    // Past the end within the last cluster: zeroes.
    if !size.is_multiple_of(r.cs) {
        let at = r.cluster_at(first) + size;
        let tail = r.get(at, (r.cs - size % r.cs) as usize);
        assert!(tail.iter().all(|&b| b == 0), "{p}: tail not zero");
    }
}

#[test]
fn whole_volume_reads_back() {
    let mut calls = 0;
    let mut v = Volume::build(sample(true), "Linux root fs", &mut |_| calls += 1).unwrap();
    assert!(calls > 0);
    assert_eq!(v.cluster_size(), 4096);
    let renamed: Vec<(String, Vec<u8>)> = v.renamed().to_vec();
    let entries = v.entries();
    let size = v.size();
    let mut r = Reader::open(&mut v);
    let (found, label) = walk(&mut r);
    assert_eq!(label, "Linux root ");
    let s = sample(true);
    let n = compare(&mut r, &s, &found);
    assert_eq!(n as u64, entries);
    // The renamed list, as Windows paths.
    let want: Vec<(&str, &[u8])> = vec![
        ("case (2).txt", b"case.txt"),
        ("a_b_.txt", b"a:b?.txt"),
        ("trail__", b"trail. "),
        ("bad\u{FFFD}name", b"bad\xFFname"),
        ("aux_.c", b"aux.c"),
    ];
    for (p, raw) in &want {
        assert!(renamed.iter().any(|(q, r)| q == p && r == raw), "{p} not in renamed list");
        assert!(found.contains_key(*p), "{p} not on the volume");
    }
    let long = renamed.iter().find(|(_, r)| r.starts_with(b"LLL")).expect("long name renamed");
    assert!(long.0.ends_with("L~.log"));
    assert_eq!(long.0.encode_utf16().count(), 255);
    assert_eq!(renamed.len(), want.len() + 1);
    assert!(found.contains_key("sub\\deeper\\deepest\\leaf.bin"));
    assert!(found.contains_key("sub\\void"));
    assert!(found.contains_key("big\\f4999.dat"));
    assert!(found.contains_key("æ—¥æœ¬èªžãƒ•ã‚¡ã‚¤ãƒ«å.txt"));
    assert!(size > 5 << 30);
}

#[test]
fn random_reads_match_one_big_read() {
    let mut v = Volume::build(sample(false), "x", &mut |_| {}).unwrap();
    let size = v.size() as usize;
    assert!(size < 200 << 20);
    let mut whole = vec![0u8; size + 3000];
    v.read_at(0, &mut whole).unwrap();
    assert!(whole[size..].iter().all(|&b| b == 0));
    let mut seed = 12345u64;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..3000 {
        let off = (rnd() % size as u64) as usize;
        let len = (rnd() % 70_000) as usize + 1;
        let len = len.min(size + 3000 - off);
        let mut b = vec![0u8; len];
        v.read_at(off as u64, &mut b).unwrap();
        assert!(b == whole[off..off + len], "read at {off} len {len}");
    }
    // Directory clusters read backwards (cursor must not go stale).
    let cs = v.cluster_size() as usize;
    let heap = v.heap_offset as usize * 512;
    for c in (0..(size - heap) / cs).rev().step_by(3) {
        let mut b = vec![0u8; cs];
        v.read_at((heap + c * cs) as u64, &mut b).unwrap();
        assert!(b == whole[heap + c * cs..heap + (c + 1) * cs]);
    }
}

#[test]
fn layout_lookups() {
    let v = Volume::build(sample(false), "x", &mut |_| {}).unwrap();
    // Extents tile the heap from cluster 2 with no gaps.
    let mut next = 2;
    for e in &v.extents {
        assert_eq!(e.start, next);
        assert!(e.len > 0);
        next += e.len;
    }
    assert_eq!(next, v.used_end);
    assert_eq!(v.used_end - 2, v.cluster_count);
    for (i, e) in v.extents.iter().enumerate() {
        assert_eq!(v.extent_of(e.start), i);
        assert_eq!(v.extent_of(e.start + e.len - 1), i);
    }
    assert_eq!(v.extents[0].what, BITMAP);
    assert_eq!(v.extents[1].what, UPCASE);
    assert_eq!(v.extents[2].what, 0);
    assert_eq!(v.recs[0].cluster, v.extents[2].start);
    // Records: a directory's children are consecutive.
    let root = &v.recs[0];
    assert_eq!(root.first, 1);
    assert!(v.recs.len() < 6000);
}

#[test]
fn cluster_size_grows_with_the_tree() {
    for (bytes, want) in [(100u64 << 30, 4096u64), (600 << 30, 8192), (20 << 40, 256 << 10)] {
        let mut s = Synth::new();
        let id = s.add(1, b"disk.img", false, bytes);
        let mut v = Volume::build(s, "", &mut |_| {}).unwrap();
        assert_eq!(v.cluster_size(), want, "{bytes}");
        // The file's last bytes, found through the directory entry.
        let mut r = Reader::open(&mut v);
        let root = r.root_cluster();
        let at = r.cluster_at(root);
        let (items, _) = Reader::<Synth>::parse_dir(&r.get(at, 4096));
        let it = &items[0];
        assert_eq!(it.len, bytes);
        let end = r.cluster_at(it.first) + bytes;
        let got = r.get(end - 10, 20);
        for (i, &b) in got.iter().enumerate() {
            let o = bytes - 10 + i as u64;
            assert_eq!(b, if o < bytes { byte_at(id, o) } else { 0 });
        }
    }
}

#[test]
fn empty_tree_and_empty_label() {
    let mut v = Volume::build(Synth::new(), "", &mut |_| {}).unwrap();
    assert!(v.size() >= 1 << 20);
    let mut r = Reader::open(&mut v);
    let (found, label) = walk(&mut r);
    assert!(found.is_empty());
    assert_eq!(label, "");
}

#[test]
fn too_big_directory_is_an_error() {
    let mut s = Synth::new();
    let d = s.add(1, b"crowded", true, 0);
    let sub = s.add(d, b"inner", true, 0);
    // 1 MiB test limit: 96-byte sets.
    for i in 0..11_000 {
        s.add(sub, format!("n{i}").as_bytes(), false, 0);
    }
    let e = Volume::build(s, "", &mut |_| {}).err().expect("must fail");
    assert!(e.to_string().contains("crowded\\inner"), "{e}");
    assert!(e.to_string().contains("too many entries"), "{e}");
}

#[test]
fn listing_errors_name_the_directory() {
    struct Broken;
    impl Tree for Broken {
        fn root(&self) -> u64 {
            1
        }
        fn list(&mut self, dir: u64) -> io::Result<Vec<Node>> {
            if dir == 1 {
                Ok(vec![Node {
                    id: 2,
                    name: b"etc".to_vec(),
                    dir: true,
                    size: 0,
                    mtime_ns: 0,
                    atime_ns: 0,
                    crtime_ns: 0,
                    read_only: false,
                    hidden: false,
                }])
            } else {
                Err(io::Error::other("bad block"))
            }
        }
        fn read(&mut self, _: u64, _: u64, _: &mut [u8]) -> io::Result<()> {
            Ok(())
        }
    }
    let e = Volume::build(Broken, "", &mut |_| {}).err().expect("must fail");
    assert_eq!(e.to_string(), "listing etc: bad block");
}

#[test]
fn volume_is_send() {
    fn send<S: Send>() {}
    send::<Volume<Synth>>();
}

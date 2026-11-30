//! A read-only exFAT volume made on the fly from a file tree, so Windows
//! can read a file system it has no driver for (ext4 on a Linux guest's
//! disk): serve the volume's bytes as a disk (the loopback iSCSI target in
//! `btu-mount`) and Windows mounts it like any other exFAT drive.
//!
//! [`Volume::build`] walks the whole tree once, metadata only, and keeps a
//! compact record per entry (see [`Volume::build`] for its size). Nothing
//! else of the volume is held in memory: every sector is made when it is
//! read.
//!
//! Layout, in 512-byte sectors:
//!
//! - 0..12: main boot region (boot sector, 8 extended boot sectors, OEM
//!   parameters, reserved, boot checksum); 12..24: its backup copy.
//! - 2048 (1 MiB): the one FAT, then zeroes up to the cluster heap, which
//!   starts on a cluster boundary.
//! - Cluster heap, from cluster 2, everything back to back with no free
//!   space: the allocation bitmap, the up-case table (the spec's
//!   recommended compressed table), the root directory, then every
//!   directory and non-empty file in walk order (breadth first), each one
//!   contiguous run of clusters.
//!
//! So every allocation is a start and a length. Those runs, sorted by start
//! cluster, are the extent table a read looks clusters up in (binary
//! search). Files and directories carry the NoFatChain flag, but the FAT is
//! still made with proper chains (entry `k` is `k + 1`, or end-of-chain at
//! the end of a run) since the root directory, bitmap and up-case table
//! need them and chkdsk checks the rest; the bitmap is all ones up to the
//! last used cluster. Directory clusters are made from the records: a
//! directory's children are consecutive records, each one's entry set is
//! 32 bytes x (2 + name units / 15), and a cursor remembers where the last
//! read stopped so reading a big directory front to back is linear.
//!
//! Cluster size is 4 KiB while that keeps the volume under 2^27 clusters
//! (512 GiB), then doubles as needed (up to 32 MiB). Space a file leaves in
//! its last cluster reads as zeroes.
//!
//! Names Windows can't take are changed, and every change is listed by
//! [`Volume::renamed`]. In order: invalid UTF-8 decodes lossily (U+FFFD);
//! `\0`..`\x1F` and `" * / : < > ? \ |` become `_`; trailing dots and
//! spaces each become `_` (so `.` is `_`, `..` is `__`); DOS device names
//! get `_` after the stem (`aux.c` is `aux_.c`); names over 255 UTF-16
//! units are cut, keeping the extension, with `~` at the cut; and names
//! that clash after exFAT up-casing (`Case` and `case`) or after the above
//! get ` (2)`, ` (3)`, ... before the extension. Untouched names are placed
//! first, so a clash renames the changed or later name, never an earlier
//! untouched one. Timestamps are stored as UTC (offset
//! +00:00, marked valid), clamped to 1980..=2107.

mod names;
mod time;
mod upcase;
mod upcase_table;

use std::collections::VecDeque;
use std::io;

/// One entry of a directory in the source tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// The source's own id (e.g. an inode number), passed back to
    /// [`Tree::list`] and [`Tree::read`].
    pub id: u64,
    /// The raw name, usually UTF-8.
    pub name: Vec<u8>,
    /// A directory (otherwise a regular file).
    pub dir: bool,
    /// File size in bytes (ignored for directories).
    pub size: u64,
    /// Times in nanoseconds since the Unix epoch, UTC.
    pub mtime_ns: i64,
    pub atime_ns: i64,
    pub crtime_ns: i64,
    pub read_only: bool,
    pub hidden: bool,
}

/// The file tree to show. Node ids are the source's own (e.g. inode numbers).
pub trait Tree: Send {
    /// Id of the root directory.
    fn root(&self) -> u64;
    /// The entries of directory `dir` (directories and regular files only).
    fn list(&mut self, dir: u64) -> io::Result<Vec<Node>>;
    /// Fill all of `buf` with the file's bytes from `offset` (the file is
    /// `size` long as listed; a read never goes past that).
    fn read(&mut self, file: u64, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

const SECTOR: u64 = 512;
const SECTOR_SHIFT: u32 = 9;
/// Sectors in one boot region.
const BOOT_SECTORS: u64 = 12;
/// Where the FAT starts, in sectors.
const FAT_OFFSET: u64 = 2048;
const FIRST_CLUSTER: u32 = 2;
/// The spec's limit on the cluster count.
const MAX_CLUSTERS: u64 = 0xFFFF_FFF5;
/// Grow the cluster size once 4 KiB clusters would be more than this many.
const PREFERRED_CLUSTERS: u64 = 1 << 27;
const MIN_CLUSTER_SHIFT: u32 = 12;
const MAX_CLUSTER_SHIFT: u32 = 25;
/// The spec's limit on a directory's size (1 MiB in tests, to test it).
const MAX_DIR_BYTES: u64 = if cfg!(test) { 1 << 20 } else { 256 << 20 };
/// Root directory entries before the files: label, bitmap, up-case table.
const ROOT_PREFIX: u64 = 3 * 32;
/// The biggest entry set: file, stream extension, 17 name entries.
const MAX_SET: usize = 19 * 32;

const ATTR_READ_ONLY: u8 = 0x01;
const ATTR_HIDDEN: u8 = 0x02;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;

/// Stream extension flags.
const ALLOCATION_POSSIBLE: u8 = 0x01;
const NO_FAT_CHAIN: u8 = 0x02;

/// What an extent holds, besides a record index.
const BITMAP: u32 = u32::MAX;
const UPCASE: u32 = u32::MAX - 1;

/// One file or directory. Children of a directory are consecutive records.
struct Rec {
    id: u64,
    /// File: its size. Directory: bytes of entries (before rounding up).
    size: u64,
    /// Directory: index of its first child record, and how many there are.
    first: u32,
    count: u32,
    /// First cluster, 0 if none.
    cluster: u32,
    /// The final name, UTF-8, in `Volume::names`.
    name_off: u32,
    name_len: u16,
    /// The name's length in UTF-16 units.
    units: u8,
    attr: u8,
    /// Create, modify, access.
    times: [u32; 3],
    /// 10 ms increments of create and modify.
    ms10: [u8; 2],
}

impl Rec {
    fn is_dir(&self) -> bool {
        self.attr & ATTR_DIRECTORY != 0
    }

    /// Clusters taken with clusters of `1 << shift` bytes. A directory
    /// always has at least one.
    fn clusters(&self, shift: u32) -> u64 {
        let n = self.size.div_ceil(1 << shift);
        if self.is_dir() { n.max(1) } else { n }
    }
}

/// Bytes of a file's entry set given its name's length in units.
fn set_bytes(units: usize) -> u64 {
    32 * (2 + units.div_ceil(15) as u64)
}

/// A run of clusters and what it holds.
#[derive(Clone, Copy)]
struct Extent {
    start: u32,
    len: u32,
    /// A record index, or [`BITMAP`] / [`UPCASE`].
    what: u32,
}

/// Where the last directory read stopped: child number `child` of
/// directory `dir` starts at byte `off` of it.
#[derive(Clone, Copy)]
struct Cursor {
    dir: u32,
    child: u32,
    off: u64,
}

/// A read-only exFAT volume generated from a [`Tree`].
pub struct Volume<T: Tree> {
    tree: T,
    recs: Vec<Rec>,
    names: Vec<u8>,
    extents: Vec<Extent>,
    renamed: Vec<(String, Vec<u8>)>,
    /// One boot region (12 sectors); the backup region is the same bytes.
    boot: Vec<u8>,
    label: Vec<u16>,
    cluster_shift: u32,
    cluster_count: u32,
    /// The first cluster after the last used one.
    used_end: u32,
    fat_sectors: u64,
    heap_offset: u64,
    bitmap_bytes: u64,
    size: u64,
    cursor: Option<Cursor>,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn shown(path: &str) -> &str {
    if path.is_empty() { "the root directory" } else { path }
}

impl<T: Tree> Volume<T> {
    /// Walk the whole tree once (metadata only) and lay the volume out.
    /// `label`: volume label (cut to 11 UTF-16 units). `progress` gets the
    /// number of entries walked so far, after each directory.
    ///
    /// Memory: 56 bytes per entry plus its name (UTF-8), 12 bytes per
    /// directory or non-empty file for the extent table, the renamed list,
    /// and the paths of directories still to walk. About 80 bytes per entry
    /// in all: some 40 MB for half a million.
    pub fn build(mut tree: T, label: &str, progress: &mut dyn FnMut(u64)) -> io::Result<Volume<T>> {
        let root = Rec {
            id: tree.root(),
            size: 0,
            first: 0,
            count: 0,
            cluster: 0,
            name_off: 0,
            name_len: 0,
            units: 0,
            attr: ATTR_DIRECTORY,
            times: [0; 3],
            ms10: [0; 2],
        };
        let mut recs = vec![root];
        let mut names_buf: Vec<u8> = Vec::new();
        let mut renamed = Vec::new();
        let mut queue: VecDeque<(u32, String)> = VecDeque::from([(0, String::new())]);
        while let Some((di, path)) = queue.pop_front() {
            let kids = tree
                .list(recs[di as usize].id)
                .map_err(|e| io::Error::new(e.kind(), format!("listing {}: {e}", shown(&path))))?;
            let first = recs.len();
            if first + kids.len() >= u32::MAX as usize {
                return Err(invalid("too many files and directories for one volume".into()));
            }
            let finals = names::assign(kids.iter().map(|k| k.name.as_slice()));
            let mut bytes = if di == 0 { ROOT_PREFIX } else { 0 };
            for (k, name) in kids.iter().zip(finals) {
                let units = name.encode_utf16().count();
                bytes += set_bytes(units);
                let child = if path.is_empty() { name.clone() } else { format!("{path}\\{name}") };
                if name.as_bytes() != k.name {
                    renamed.push((child.clone(), k.name.clone()));
                }
                let name_off = u32::try_from(names_buf.len())
                    .map_err(|_| invalid("the names of all files add up to more than 4 GiB".into()))?;
                names_buf.extend_from_slice(name.as_bytes());
                let (c, m, a) = (time::stamp(k.crtime_ns), time::stamp(k.mtime_ns), time::stamp(k.atime_ns));
                let mut attr = if k.dir { ATTR_DIRECTORY } else { ATTR_ARCHIVE };
                if k.read_only {
                    attr |= ATTR_READ_ONLY;
                }
                if k.hidden {
                    attr |= ATTR_HIDDEN;
                }
                if k.dir {
                    queue.push_back((recs.len() as u32, child));
                }
                recs.push(Rec {
                    id: k.id,
                    size: if k.dir { 0 } else { k.size },
                    first: 0,
                    count: 0,
                    cluster: 0,
                    name_off,
                    name_len: name.len() as u16,
                    units: units as u8,
                    attr,
                    times: [c.packed, m.packed, a.packed],
                    ms10: [c.ms10, m.ms10],
                });
            }
            if bytes > MAX_DIR_BYTES {
                return Err(invalid(format!(
                    "{} has too many entries for exFAT: {} entries need {} MiB, the limit is 256 MiB",
                    shown(&path),
                    kids.len(),
                    bytes.div_ceil(1 << 20)
                )));
            }
            let d = &mut recs[di as usize];
            d.first = first as u32;
            d.count = kids.len() as u32;
            d.size = bytes;
            progress(recs.len() as u64 - 1);
        }
        recs.shrink_to_fit();
        names_buf.shrink_to_fit();
        Self::lay_out(tree, recs, names_buf, renamed, names::label(label))
    }

    fn lay_out(
        tree: T,
        mut recs: Vec<Rec>,
        names: Vec<u8>,
        renamed: Vec<(String, Vec<u8>)>,
        label: Vec<u16>,
    ) -> io::Result<Volume<T>> {
        // Clusters needed at each cluster size: smallest within the
        // preferred count, else smallest within the spec's limit.
        let need = |shift: u32| -> u64 {
            let cs = 1u64 << shift;
            let data = upcase::TABLE_BYTES.div_ceil(cs) + recs.iter().map(|r| r.clusters(shift)).sum::<u64>();
            let mut bitmap = 1;
            loop {
                let b = (data + bitmap).div_ceil(8).div_ceil(cs).max(1);
                if b == bitmap {
                    return data + bitmap;
                }
                bitmap = b;
            }
        };
        let sizes: Vec<(u32, u64)> = (MIN_CLUSTER_SHIFT..=MAX_CLUSTER_SHIFT).map(|s| (s, need(s))).collect();
        let &(shift, total) = sizes
            .iter()
            .find(|&&(_, n)| n <= PREFERRED_CLUSTERS)
            .or_else(|| sizes.iter().find(|&&(_, n)| n <= MAX_CLUSTERS))
            .ok_or_else(|| invalid("the files are too big for one exFAT volume".into()))?;
        let cs = 1u64 << shift;
        let bitmap_bytes = total.div_ceil(8);

        let mut extents = Vec::with_capacity(recs.len() + 2);
        let mut next = u64::from(FIRST_CLUSTER);
        let mut push = |extents: &mut Vec<Extent>, n: u64, what: u32| -> u32 {
            let start = next as u32;
            extents.push(Extent { start, len: n as u32, what });
            next += n;
            start
        };
        push(&mut extents, bitmap_bytes.div_ceil(cs).max(1), BITMAP);
        push(&mut extents, upcase::TABLE_BYTES.div_ceil(cs), UPCASE);
        for (i, r) in recs.iter_mut().enumerate() {
            let n = r.clusters(shift);
            if n > 0 {
                r.cluster = push(&mut extents, n, i as u32);
            }
        }
        debug_assert_eq!(next - u64::from(FIRST_CLUSTER), total);

        let sectors_per_cluster = cs / SECTOR;
        let fat_sectors = ((total + 2) * 4).div_ceil(SECTOR);
        let heap_offset = (FAT_OFFSET + fat_sectors).next_multiple_of(sectors_per_cluster);
        let volume_sectors = heap_offset + total * sectors_per_cluster;
        if heap_offset > u64::from(u32::MAX) {
            return Err(invalid("the FAT would be too big for exFAT".into()));
        }

        let mut v = Volume {
            tree,
            recs,
            names,
            extents,
            renamed,
            boot: Vec::new(),
            label,
            cluster_shift: shift,
            cluster_count: total as u32,
            used_end: next as u32,
            fat_sectors,
            heap_offset,
            bitmap_bytes,
            size: volume_sectors * SECTOR,
            cursor: None,
        };
        v.boot = v.boot_region();
        Ok(v)
    }

    fn boot_region(&self) -> Vec<u8> {
        let s = SECTOR as usize;
        let mut r = vec![0u8; BOOT_SECTORS as usize * s];
        let b = &mut r[..s];
        b[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        b[3..11].copy_from_slice(b"EXFAT   ");
        // 11..64 must be zero; PartitionOffset (64) 0 = unknown.
        b[72..80].copy_from_slice(&(self.size / SECTOR).to_le_bytes());
        b[80..84].copy_from_slice(&(FAT_OFFSET as u32).to_le_bytes());
        b[84..88].copy_from_slice(&(self.fat_sectors as u32).to_le_bytes());
        b[88..92].copy_from_slice(&(self.heap_offset as u32).to_le_bytes());
        b[92..96].copy_from_slice(&self.cluster_count.to_le_bytes());
        b[96..100].copy_from_slice(&self.recs[0].cluster.to_le_bytes());
        b[100..104].copy_from_slice(&self.serial().to_le_bytes());
        b[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
        // VolumeFlags (106): 0, clean, first FAT active.
        b[108] = SECTOR_SHIFT as u8;
        b[109] = (self.cluster_shift - SECTOR_SHIFT) as u8;
        b[110] = 1; // NumberOfFats
        b[111] = 0x80; // DriveSelect
        b[112] = 100; // PercentInUse: nothing is free.
        // Boot code: halt.
        b[120..510].fill(0xF4);
        b[510] = 0x55;
        b[511] = 0xAA;
        // Extended boot sectors 1..=8: just the signature.
        for i in 1..=8 {
            r[i * s + 510] = 0x55;
            r[i * s + 511] = 0xAA;
        }
        // OEM parameters (9) and reserved (10) stay zero. Checksum over
        // sectors 0..11, skipping VolumeFlags and PercentInUse.
        let mut c = 0u32;
        for (i, &byte) in r[..11 * s].iter().enumerate() {
            if matches!(i, 106 | 107 | 112) {
                continue;
            }
            c = c.rotate_right(1).wrapping_add(u32::from(byte));
        }
        for w in r[11 * s..].as_chunks_mut::<4>().0 {
            *w = c.to_le_bytes();
        }
        r
    }

    /// A volume serial number that is the same for the same tree.
    fn serial(&self) -> u32 {
        let mut h = 0x811C_9DC5u32;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
            }
        };
        for u in &self.label {
            mix(&u.to_le_bytes());
        }
        mix(&(self.recs.len() as u64).to_le_bytes());
        mix(&self.size.to_le_bytes());
        mix(&self.names[..self.names.len().min(4096)]);
        h
    }

    /// The volume's size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Bytes per cluster.
    pub fn cluster_size(&self) -> u64 {
        1 << self.cluster_shift
    }

    /// Files and directories on the volume (not counting the root).
    pub fn entries(&self) -> u64 {
        self.recs.len() as u64 - 1
    }

    /// Names that had to change, as (path as Windows sees it relative to
    /// the volume root, `\`-separated; original raw name bytes).
    pub fn renamed(&self) -> &[(String, Vec<u8>)] {
        &self.renamed
    }

    /// Fill `buf` from byte `offset` of the volume (offsets past the end
    /// read as zeroes).
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut pos = offset;
        let mut done = 0;
        while done < buf.len() {
            let n = self.read_piece(pos, &mut buf[done..])?;
            done += n;
            pos += n as u64;
        }
        Ok(())
    }

    /// Fill a non-empty start of `out` with bytes from `pos`, up to the end
    /// of whatever is there; returns how many.
    fn read_piece(&mut self, pos: u64, out: &mut [u8]) -> io::Result<usize> {
        let boot_end = 2 * BOOT_SECTORS * SECTOR;
        let fat_start = FAT_OFFSET * SECTOR;
        let fat_end = fat_start + self.fat_sectors * SECTOR;
        let heap_start = self.heap_offset * SECTOR;
        let fill_zero = |out: &mut [u8], end: u64| {
            let n = out.len().min((end - pos) as usize);
            out[..n].fill(0);
            n
        };
        if pos >= self.size {
            out.fill(0);
            return Ok(out.len());
        }
        if pos < boot_end {
            let i = (pos % (BOOT_SECTORS * SECTOR)) as usize;
            let n = out.len().min(self.boot.len() - i);
            out[..n].copy_from_slice(&self.boot[i..i + n]);
            return Ok(n);
        }
        if pos < fat_start {
            return Ok(fill_zero(out, fat_start));
        }
        if pos < fat_end {
            let n = out.len().min((fat_end - pos) as usize);
            self.fill_fat(pos - fat_start, &mut out[..n]);
            return Ok(n);
        }
        if pos < heap_start {
            return Ok(fill_zero(out, heap_start));
        }
        let rel = pos - heap_start;
        let cluster = u64::from(FIRST_CLUSTER) + (rel >> self.cluster_shift);
        if cluster >= u64::from(self.used_end) {
            return Ok(fill_zero(out, self.size));
        }
        let cluster = cluster as u32;
        let e = self.extents[self.extent_of(cluster)];
        let ext_start = heap_start + (u64::from(e.start - FIRST_CLUSTER) << self.cluster_shift);
        let ext_end = ext_start + (u64::from(e.len) << self.cluster_shift);
        let off = pos - ext_start;
        let n = out.len().min((ext_end - pos) as usize);
        let out = &mut out[..n];
        match e.what {
            BITMAP => self.fill_bitmap(off, out),
            UPCASE => {
                let t = upcase::table_bytes();
                out.fill(0);
                if off < t.len() as u64 {
                    let m = n.min(t.len() - off as usize);
                    out[..m].copy_from_slice(&t[off as usize..off as usize + m]);
                }
            }
            i if self.recs[i as usize].is_dir() => self.fill_dir(i, off, out),
            i => {
                let r = &self.recs[i as usize];
                let m = if off < r.size { n.min((r.size - off) as usize) } else { 0 };
                let id = r.id;
                if m > 0 {
                    self.tree.read(id, off, &mut out[..m])?;
                }
                out[m..].fill(0);
            }
        }
        Ok(n)
    }

    /// Index of the extent holding `cluster` (which must be in use).
    fn extent_of(&self, cluster: u32) -> usize {
        self.extents.partition_point(|e| e.start + e.len <= cluster)
    }

    fn fill_fat(&self, rel: u64, out: &mut [u8]) {
        let mut k = rel / 4;
        let mut skip = (rel % 4) as usize;
        let mut e = self.extent_of(k.clamp(2, u64::from(u32::MAX)) as u32);
        let mut i = 0;
        while i < out.len() {
            let v: u32 = match k {
                0 => 0xFFFF_FFF8,
                1 => 0xFFFF_FFFF,
                k if k >= u64::from(self.used_end) => 0,
                k => {
                    let k = k as u32;
                    while self.extents[e].start + self.extents[e].len <= k {
                        e += 1;
                    }
                    let x = self.extents[e];
                    if k == x.start + x.len - 1 { 0xFFFF_FFFF } else { k + 1 }
                }
            };
            let b = v.to_le_bytes();
            let take = (4 - skip).min(out.len() - i);
            out[i..i + take].copy_from_slice(&b[skip..skip + take]);
            i += take;
            skip = 0;
            k += 1;
        }
    }

    fn fill_bitmap(&self, off: u64, out: &mut [u8]) {
        let used = u64::from(self.used_end - FIRST_CLUSTER);
        let full = used / 8;
        for (j, b) in out.iter_mut().enumerate() {
            let at = off + j as u64;
            *b = if at < full {
                0xFF
            } else if at == full && at < self.bitmap_bytes {
                ((1u16 << (used % 8)) - 1) as u8
            } else {
                0
            };
        }
    }

    /// Bytes `off..off + out.len()` of directory record `di`.
    fn fill_dir(&mut self, di: u32, off: u64, out: &mut [u8]) {
        out.fill(0);
        let end = off + out.len() as u64;
        let mut set = [0u8; MAX_SET];
        let copy = |out: &mut [u8], src: &[u8], start: u64| {
            // `src` holds dir bytes start..start + len.
            let from = off.max(start);
            let to = end.min(start + src.len() as u64);
            if from < to {
                out[(from - off) as usize..(to - off) as usize]
                    .copy_from_slice(&src[(from - start) as usize..(to - start) as usize]);
            }
        };
        let (first, count) = {
            let d = &self.recs[di as usize];
            (d.first, d.count)
        };
        let mut pos = if di == 0 { ROOT_PREFIX } else { 0 };
        let mut child = 0u32;
        if di == 0 && off < ROOT_PREFIX {
            self.root_prefix(&mut set[..ROOT_PREFIX as usize]);
            copy(out, &set[..ROOT_PREFIX as usize], 0);
        }
        if let Some(c) = self.cursor
            && c.dir == di
            && c.off <= off
        {
            pos = c.off;
            child = c.child;
        }
        let mut last = None;
        while child < count && pos < end {
            let r = &self.recs[(first + child) as usize];
            let len = set_bytes(usize::from(r.units));
            if pos + len > off {
                let n = self.entry_set(r, &mut set);
                copy(out, &set[..n], pos);
                last = Some(Cursor { dir: di, child, off: pos });
            }
            pos += len;
            child += 1;
        }
        if last.is_some() {
            self.cursor = last;
        }
    }

    /// The root's first three entries: label, bitmap, up-case table.
    fn root_prefix(&self, out: &mut [u8]) {
        out.fill(0);
        let e = &mut out[0..32];
        e[0] = if self.label.is_empty() { 0x03 } else { 0x83 };
        e[1] = self.label.len() as u8;
        for (i, u) in self.label.iter().enumerate() {
            e[2 + i * 2..4 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        let bitmap = self.extents[0];
        let e = &mut out[32..64];
        e[0] = 0x81;
        e[20..24].copy_from_slice(&bitmap.start.to_le_bytes());
        e[24..32].copy_from_slice(&self.bitmap_bytes.to_le_bytes());
        let up = self.extents[1];
        let e = &mut out[64..96];
        e[0] = 0x82;
        e[4..8].copy_from_slice(&upcase::table_checksum().to_le_bytes());
        e[20..24].copy_from_slice(&up.start.to_le_bytes());
        e[24..32].copy_from_slice(&upcase::TABLE_BYTES.to_le_bytes());
    }

    /// The entry set of record `r` into `out`; returns its length.
    fn entry_set(&self, r: &Rec, out: &mut [u8; MAX_SET]) -> usize {
        let name = &self.names[r.name_off as usize..r.name_off as usize + usize::from(r.name_len)];
        let name: Vec<u16> = std::str::from_utf8(name).unwrap_or("_").encode_utf16().collect();
        let parts = name.len().div_ceil(15);
        let len = 32 * (2 + parts);
        let out = &mut out[..len];
        out.fill(0);
        out[0] = 0x85;
        out[1] = (1 + parts) as u8;
        out[4..6].copy_from_slice(&u16::from(r.attr).to_le_bytes());
        out[8..12].copy_from_slice(&r.times[0].to_le_bytes());
        out[12..16].copy_from_slice(&r.times[1].to_le_bytes());
        out[16..20].copy_from_slice(&r.times[2].to_le_bytes());
        out[20] = r.ms10[0];
        out[21] = r.ms10[1];
        out[22..25].fill(time::UTC);

        let length = if r.is_dir() { r.clusters(self.cluster_shift) << self.cluster_shift } else { r.size };
        let s = &mut out[32..64];
        s[0] = 0xC0;
        s[1] = if r.cluster == 0 { ALLOCATION_POSSIBLE } else { ALLOCATION_POSSIBLE | NO_FAT_CHAIN };
        s[3] = name.len() as u8;
        s[4..6].copy_from_slice(&upcase::name_hash(&name).to_le_bytes());
        s[8..16].copy_from_slice(&length.to_le_bytes());
        s[20..24].copy_from_slice(&r.cluster.to_le_bytes());
        s[24..32].copy_from_slice(&length.to_le_bytes());
        for (j, chunk) in name.chunks(15).enumerate() {
            let e = &mut out[64 + j * 32..96 + j * 32];
            e[0] = 0xC1;
            for (i, u) in chunk.iter().enumerate() {
                e[2 + i * 2..4 + i * 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        let mut c = 0u16;
        for (i, &b) in out.iter().enumerate() {
            if i != 2 && i != 3 {
                c = c.rotate_right(1).wrapping_add(u16::from(b));
            }
        }
        out[2..4].copy_from_slice(&c.to_le_bytes());
        len
    }
}

#[cfg(test)]
mod tests;

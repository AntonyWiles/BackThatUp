//! A read-only ext2/ext3/ext4 reader, for backing up Linux guests' virtual
//! disks from a host shadow copy while the VM runs.
//!
//! Such a filesystem is crash-consistent at best: what a power cut would
//! leave. So [`Fs::open`] first does what the kernel or e2fsck would do on
//! the next mount, a jbd2 journal replay (see [`journal`]), but entirely in
//! memory: the result is an overlay `block → journal copy` consulted before
//! the device on every read, metadata and data alike. Nothing is ever
//! written. Orphan inodes are left alone (they still read fine).
//!
//! Layout support: block sizes 1–64 KiB, 32/64-byte group descriptors,
//! `flex_bg`, `meta_bg`, `sparse_super`/`sparse_super2`, extent trees of
//! any depth (unwritten extents read as zeroes), classic block maps with
//! holes, inline data (files and directories), htree directories (read
//! linearly: the index blocks hide behind entries with inode 0),
//! filetype-less directories, nanosecond/epoch timestamps, `huge_file`.
//! Encrypted inodes are refused with [`Error::Unsupported`] rather than
//! returning ciphertext.
//!
//! Every on-disk number is untrusted: block numbers are checked against
//! the filesystem size (which is checked against the device size), extent
//! trees must lose one level of depth per step, directory entry chains
//! must move forward inside their block, and the journal walk is bounded by
//! the journal's length. Corrupt structures give [`Error::Corrupt`], never
//! a panic or a hang. Checksums are verified where cheap (superblock, group
//! descriptors, journal); a mismatch is noted in [`Fs::warnings`] and
//! reading goes on, except that a journal block failing its checksum is not
//! replayed.
//!
//! Speed: group descriptors are parsed once, metadata blocks (inode
//! tables, extent and indirect blocks) go through a small cache, and file
//! data is read in runs: one extent is one device read.

mod crc;
mod inode;
pub mod journal;
mod map;
mod sb;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io;
use std::sync::Arc;

use inode::{FL_ENCRYPT, FL_EXTENTS, FL_INLINE_DATA, Inode, RawEntry, kind_from_dirent, parse_dirents};
use journal::{JournalIo, Redirect};
use map::Run;
use sb::{Group, Superblock};

/// Where the filesystem's bytes come from (a partition inside a virtual disk).
pub trait Device: Send {
    /// Size in bytes.
    fn size(&self) -> u64;
    /// Fill all of `buf` from `offset`.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

/// Why an operation failed.
#[derive(Debug)]
pub enum Error {
    /// The device could not be read.
    Io(io::Error),
    /// An on-disk structure makes no sense.
    Corrupt(String),
    /// A feature this reader does not handle (encryption, an external journal, ...).
    Unsupported(String),
    /// The request does not fit the inode (not a directory, no such inode, ...).
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "read error: {e}"),
            Error::Corrupt(m) => write!(f, "corrupt ext filesystem: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

/// File type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    CharDev,
    BlockDev,
    Fifo,
    Socket,
    Unknown,
}

/// An inode's metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    /// Inode number.
    pub ino: u32,
    /// File type.
    pub kind: Kind,
    /// Full `i_mode`: type bits and permission bits.
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    /// Size in bytes.
    pub size: u64,
    /// Hard link count.
    pub links: u16,
    /// Timestamps in nanoseconds since the Unix epoch.
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    /// Creation time, if the inode is large enough to store one.
    pub crtime_ns: Option<i64>,
    /// `i_flags` (`EXT4_*_FL`).
    pub flags: u32,
    /// Allocated space in 512-byte units, as Linux `stat` reports it
    /// (`st_blocks`; inline-data files count their bytes rounded up).
    pub blocks: u64,
    /// (major, minor) for character and block devices.
    pub rdev: Option<(u32, u32)>,
}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Name as stored (not necessarily UTF-8).
    pub name: Vec<u8>,
    /// Inode number.
    pub ino: u32,
    /// File type (from the entry, or from the inode in filetype-less directories).
    pub kind: Kind,
}

/// The number of warnings kept; later ones are dropped.
const MAX_WARNINGS: usize = 200;
/// Bytes of metadata blocks kept in the cache.
const CACHE_BYTES: usize = 16 << 20;
/// Directory blocks read at once.
const DIR_CHUNK: u64 = 64;

/// A small FIFO cache of metadata blocks.
struct Cache {
    map: HashMap<u64, Arc<[u8]>>,
    order: VecDeque<u64>,
    cap: usize,
}

impl Cache {
    fn new(block_size: u32) -> Cache {
        Cache { map: HashMap::new(), order: VecDeque::new(), cap: (CACHE_BYTES / block_size as usize).max(64) }
    }
    fn get(&self, b: u64) -> Option<Arc<[u8]>> {
        self.map.get(&b).cloned()
    }
    fn put(&mut self, b: u64, data: Arc<[u8]>) {
        if self.map.len() >= self.cap
            && let Some(old) = self.order.pop_front()
        {
            self.map.remove(&old);
        }
        if self.map.insert(b, data).is_none() {
            self.order.push_back(b);
        }
    }
    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

/// An open ext2/3/4 filesystem.
pub struct Fs {
    dev: Box<dyn Device>,
    sb: Superblock,
    groups: Vec<Group>,
    overlay: BTreeMap<u64, Redirect>,
    replayed: Option<u32>,
    cache: Cache,
    last_inode: Option<(u32, Arc<Inode>)>,
    warnings: Vec<String>,
}

const SUPPORTED_INCOMPAT: u32 = sb::INCOMPAT_FILETYPE
    | sb::INCOMPAT_RECOVER
    | sb::INCOMPAT_META_BG
    | 0x40 // extents
    | sb::INCOMPAT_64BIT
    | 0x100 // mmp
    | sb::INCOMPAT_FLEX_BG
    | 0x400 // ea_inode
    | 0x1000 // dirdata
    | sb::INCOMPAT_CSUM_SEED
    | 0x4000 // largedir
    | sb::INCOMPAT_INLINE_DATA
    | 0x1_0000 // encrypt (refused per inode)
    | 0x2_0000; // casefold (names read as stored)

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl Fs {
    /// The root directory's inode.
    pub const ROOT: u32 = 2;

    /// Read the superblock and group descriptors and replay the journal in
    /// memory (nothing is ever written).
    pub fn open(mut dev: Box<dyn Device>) -> Result<Fs, Error> {
        let mut b = vec![0u8; sb::SB_SIZE];
        dev.read_at(sb::SB_OFFSET, &mut b)?;
        let sb = Superblock::parse(&b, dev.size())?;
        if sb.incompat & sb::INCOMPAT_JOURNAL_DEV != 0 {
            return Err(Error::Unsupported("this is an external journal device, not a filesystem".into()));
        }
        let unknown = sb.incompat & !SUPPORTED_INCOMPAT;
        if unknown != 0 {
            return Err(Error::Unsupported(format!("incompatible filesystem features {unknown:#x}")));
        }
        let mut fs = Fs {
            dev,
            cache: Cache::new(sb.block_size),
            sb,
            groups: Vec::new(),
            overlay: BTreeMap::new(),
            replayed: None,
            last_inode: None,
            warnings: Vec::new(),
        };
        if !fs.sb.csum_ok {
            fs.warn("superblock checksum mismatch".into());
        }
        fs.load_groups()?;
        fs.recover()?;
        Ok(fs)
    }

    /// Cheap check: is there an ext2/3/4 superblock here? (for detecting
    /// the fs type of a partition)
    pub fn probe(dev: &mut dyn Device) -> bool {
        let size = dev.size();
        if size < sb::SB_OFFSET + sb::SB_SIZE as u64 {
            return false;
        }
        let mut b = vec![0u8; sb::SB_SIZE];
        dev.read_at(sb::SB_OFFSET, &mut b).is_ok() && Superblock::parse(&b, size).is_ok()
    }

    /// Volume label (lossy UTF-8).
    pub fn label(&self) -> String {
        let n = &self.sb.volume_name;
        let end = n.iter().position(|&c| c == 0).unwrap_or(n.len());
        String::from_utf8_lossy(&n[..end]).into_owned()
    }

    /// Filesystem UUID.
    pub fn uuid(&self) -> [u8; 16] {
        self.sb.uuid
    }

    /// Block size in bytes.
    pub fn block_size(&self) -> u32 {
        self.sb.block_size
    }

    /// Size of the filesystem in blocks.
    pub fn total_blocks(&self) -> u64 {
        self.sb.blocks_count
    }

    /// Free blocks, summed over the group descriptors (after replay), as
    /// the kernel counts them at mount: the superblock's own count is only
    /// updated now and then, so it is stale on a filesystem that was not
    /// unmounted cleanly.
    pub fn free_blocks(&self) -> u64 {
        self.groups.iter().map(|g| u64::from(g.free_blocks)).sum::<u64>() * u64::from(self.sb.cluster_ratio)
    }

    /// Whether the journal needed replaying, and how many transactions were applied.
    pub fn replayed(&self) -> Option<u32> {
        self.replayed
    }

    /// Problems noticed so far that did not stop reading (checksum
    /// mismatches, skipped journal blocks, corrupt directory blocks).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn warn(&mut self, w: String) {
        if self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(w);
        }
    }

    // ---- raw reading ----

    /// Read bytes at a partition offset, through the journal overlay.
    fn read_bytes(&mut self, off: u64, buf: &mut [u8]) -> Result<(), Error> {
        if buf.is_empty() {
            return Ok(());
        }
        if self.overlay.is_empty() {
            return Ok(self.dev.read_at(off, buf)?);
        }
        let bs = u64::from(self.sb.block_size);
        let len = buf.len() as u64;
        let first = off / bs;
        let last = (off + len - 1) / bs;
        let hits: Vec<(u64, Redirect)> = self.overlay.range(first..=last).map(|(&k, &v)| (k, v)).collect();
        let mut pos = off;
        let mut done = 0usize;
        let mut tmp = Vec::new();
        for (blk, r) in hits {
            let bstart = blk * bs;
            if bstart > pos {
                let n = (bstart - pos) as usize;
                self.dev.read_at(pos, &mut buf[done..done + n])?;
                done += n;
                pos = bstart;
            }
            tmp.resize(bs as usize, 0);
            self.dev.read_at(r.phys * bs, &mut tmp)?;
            if r.escape {
                tmp[..4].copy_from_slice(&journal::MAGIC.to_be_bytes());
            }
            let s = (pos - bstart) as usize;
            let n = (bs as usize - s).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&tmp[s..s + n]);
            done += n;
            pos += n as u64;
        }
        if done < buf.len() {
            self.dev.read_at(pos, &mut buf[done..])?;
        }
        Ok(())
    }

    /// One metadata block, cached.
    fn block(&mut self, b: u64) -> Result<Arc<[u8]>, Error> {
        if b >= self.sb.blocks_count {
            return Err(Error::Corrupt(format!("block {b} is past the end of the filesystem")));
        }
        if let Some(x) = self.cache.get(b) {
            return Ok(x);
        }
        let mut buf = vec![0u8; self.sb.block_size as usize];
        self.read_bytes(b * u64::from(self.sb.block_size), &mut buf)?;
        let a: Arc<[u8]> = Arc::from(buf);
        self.cache.put(b, a.clone());
        Ok(a)
    }

    fn load_groups(&mut self) -> Result<(), Error> {
        let bs = self.sb.block_size as usize;
        let ds = self.sb.desc_size as usize;
        let dpb = self.sb.desc_per_block();
        let mut groups = Vec::with_capacity(self.sb.groups as usize);
        let mut buf = vec![0u8; bs];
        for i in 0..self.sb.gdt_blocks() {
            let blk = self.sb.desc_block(i);
            if blk >= self.sb.blocks_count {
                return Err(Error::Corrupt(format!("group descriptor block {blk} is past the end")));
            }
            self.read_bytes(blk * bs as u64, &mut buf)?;
            for k in 0..dpb {
                let g = i * dpb + k;
                if g >= self.sb.groups {
                    break;
                }
                let at = k as usize * ds;
                groups.push(Group::parse(&self.sb, g, &buf[at..at + ds]));
            }
        }
        let bad = groups.iter().filter(|g| !g.csum_ok).count();
        if bad > 0 {
            self.warn(format!("{bad} group descriptors fail their checksum"));
        }
        self.groups = groups;
        Ok(())
    }

    // ---- journal ----

    fn recover(&mut self) -> Result<(), Error> {
        let needs = self.sb.incompat & sb::INCOMPAT_RECOVER != 0;
        if self.sb.compat & sb::COMPAT_HAS_JOURNAL == 0 {
            if needs {
                self.warn("the filesystem needs recovery but has no journal".into());
            }
            return Ok(());
        }
        if self.sb.journal_inum == 0 {
            if needs {
                self.warn("the filesystem needs recovery from an external journal, which is not available".into());
            }
            return Ok(());
        }
        let out = match self.read_journal() {
            Ok(o) => o,
            Err(e) => {
                self.warn(format!("journal not replayed: {e}"));
                return Ok(());
            }
        };
        for w in out.warnings {
            self.warn(w);
        }
        if !out.needed {
            return Ok(());
        }
        self.replayed = Some(out.transactions);
        if out.overlay.is_empty() {
            return Ok(());
        }
        self.overlay = out.overlay;
        self.cache.clear();
        self.last_inode = None;
        let mut b = vec![0u8; sb::SB_SIZE];
        self.read_bytes(sb::SB_OFFSET, &mut b)?;
        let new = Superblock::parse(&b, self.dev.size())
            .map_err(|e| Error::Corrupt(format!("superblock after journal replay: {e}")))?;
        if new.block_size != self.sb.block_size {
            return Err(Error::Corrupt("journal replay changed the block size".into()));
        }
        self.sb = new;
        self.load_groups()?;
        self.cache.clear();
        Ok(())
    }

    fn read_journal(&mut self) -> Result<journal::Outcome, Error> {
        let ino = self.sb.journal_inum;
        let inode = self.inode(ino)?;
        let bs = u64::from(self.sb.block_size);
        let nblocks = inode.size / bs;
        if nblocks > u64::from(u32::MAX) {
            return Err(Error::Corrupt("journal inode is impossibly large".into()));
        }
        let mut runs: Vec<(u64, u64, u64)> = Vec::new();
        let mut l = 0;
        while l < nblocks {
            let run = self.map(&inode, l)?;
            let Some(p) = run.phys else {
                return Err(Error::Corrupt(format!("journal has a hole at block {l}")));
            };
            let len = run.len.min(nblocks - l);
            runs.push((l, p, len));
            l += len;
        }
        let mut io = JIo { dev: &mut *self.dev, runs, bs, len: nblocks };
        journal::recover(&mut io, self.sb.block_size, self.sb.blocks_count)
    }

    // ---- inodes ----

    fn inode(&mut self, ino: u32) -> Result<Arc<Inode>, Error> {
        if let Some((i, x)) = &self.last_inode
            && *i == ino
        {
            return Ok(x.clone());
        }
        if ino == 0 || ino > self.sb.inodes_count {
            return Err(Error::Invalid(format!("inode {ino} does not exist")));
        }
        let ipg = self.sb.inodes_per_group;
        let g = ((ino - 1) / ipg) as usize;
        let idx = u64::from((ino - 1) % ipg);
        let grp = *self
            .groups
            .get(g)
            .ok_or_else(|| Error::Corrupt(format!("inode {ino} is in a group that does not exist")))?;
        let isz = usize::from(self.sb.inode_size);
        let raw = if self.sb.has_group_csum() && grp.flags & sb::BG_INODE_UNINIT != 0 {
            vec![0u8; isz]
        } else {
            let bs = u64::from(self.sb.block_size);
            let off = idx * isz as u64;
            let blk = grp
                .inode_table
                .checked_add(off / bs)
                .ok_or_else(|| Error::Corrupt(format!("inode table of group {g} is out of range")))?;
            let within = (off % bs) as usize;
            let b = self.block(blk)?;
            b[within..within + isz].to_vec()
        };
        let x = Arc::new(Inode::parse(raw, self.sb.ro_compat & sb::RO_COMPAT_HUGE_FILE != 0));
        self.last_inode = Some((ino, x.clone()));
        Ok(x)
    }

    fn map(&mut self, inode: &Inode, lblk: u64) -> Result<Run, Error> {
        let blocks = self.sb.blocks_count;
        let bs = self.sb.block_size;
        let mut rd = |b: u64| self.block(b);
        if inode.flags & FL_EXTENTS != 0 {
            map::extent_map(inode.iblock(), lblk, blocks, &mut rd)
        } else {
            map::block_map(inode.iblock(), lblk, bs, blocks, &mut rd)
        }
    }

    fn refuse_encrypted(inode: &Inode, ino: u32) -> Result<(), Error> {
        if inode.flags & FL_ENCRYPT != 0 {
            return Err(Error::Unsupported(format!("inode {ino} is encrypted")));
        }
        Ok(())
    }

    /// An inode's metadata.
    pub fn stat(&mut self, ino: u32) -> Result<Stat, Error> {
        let i = self.inode(ino)?;
        let kind = i.kind();
        Ok(Stat {
            ino,
            kind,
            mode: i.mode,
            uid: i.uid,
            gid: i.gid,
            size: i.size,
            links: i.links,
            atime_ns: i.time(0x08, 0x8C),
            mtime_ns: i.time(0x10, 0x88),
            ctime_ns: i.time(0x0C, 0x84),
            crtime_ns: i.crtime(),
            flags: i.flags,
            blocks: {
                // Like the kernel's stat: an inline-data file reports at least
                // the sectors its bytes would take, so it does not look sparse.
                let b = i.sectors(self.sb.block_size);
                if kind == Kind::File && i.flags & FL_INLINE_DATA != 0 { b + i.size.div_ceil(512) } else { b }
            },
            rdev: matches!(kind, Kind::CharDev | Kind::BlockDev).then(|| i.rdev()),
        })
    }

    /// Read file (or directory, or symlink) bytes from `offset`; returns
    /// the number of bytes read, short only at the end of the file. Holes
    /// and unwritten extents read as zeroes.
    pub fn read(&mut self, ino: u32, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let inode = self.inode(ino)?;
        Self::refuse_encrypted(&inode, ino)?;
        if offset >= inode.size || buf.is_empty() {
            return Ok(0);
        }
        let n = (inode.size - offset).min(buf.len() as u64) as usize;
        let out = &mut buf[..n];
        let cluster = u64::from(self.sb.block_size) * u64::from(self.sb.cluster_ratio);
        if inode.flags & FL_INLINE_DATA != 0 {
            let mut data = inode.iblock().to_vec();
            if let Some(t) = inode.inline_tail() {
                data.extend_from_slice(t);
            }
            copy_zero_filled(&data, offset, out);
        } else if inode.kind() == Kind::Symlink && inode.is_fast_symlink(self.sb.block_size, cluster) {
            copy_zero_filled(inode.iblock(), offset, out);
        } else {
            self.read_mapped(&inode, offset, out)?;
        }
        Ok(n)
    }

    fn read_mapped(&mut self, inode: &Inode, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let bs = u64::from(self.sb.block_size);
        let mut pos = offset;
        let mut done = 0usize;
        while done < out.len() {
            let lblk = pos / bs;
            let within = pos % bs;
            let run = self.map(inode, lblk)?;
            let avail = run.len.saturating_mul(bs) - within;
            let take = avail.min((out.len() - done) as u64) as usize;
            let dst = &mut out[done..done + take];
            match run.phys {
                None => dst.fill(0),
                Some(p) => self.read_bytes(p * bs + within, dst)?,
            }
            done += take;
            pos += take as u64;
        }
        Ok(())
    }

    /// A symlink's target.
    pub fn read_link(&mut self, ino: u32) -> Result<Vec<u8>, Error> {
        let inode = self.inode(ino)?;
        if inode.kind() != Kind::Symlink {
            return Err(Error::Invalid(format!("inode {ino} is not a symlink")));
        }
        Self::refuse_encrypted(&inode, ino)?;
        if inode.size > 65536 {
            return Err(Error::Corrupt(format!("symlink {ino} is {} bytes long", inode.size)));
        }
        let mut v = vec![0u8; inode.size as usize];
        let n = self.read(ino, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }

    /// Byte ranges on the device `(offset, length)`, sorted and merged,
    /// holding the inode's blocks: data blocks (unwritten and past-EOF
    /// preallocated ones included) plus extent-tree / indirect blocks. Empty
    /// for inline data, fast symlinks and devices. Used to leave a big file
    /// (a swap file, say) out of a partition image.
    pub fn file_ranges(&mut self, ino: u32) -> Result<Vec<(u64, u64)>, Error> {
        let inode = self.inode(ino)?;
        let cluster = u64::from(self.sb.block_size) * u64::from(self.sb.cluster_ratio);
        let kind = inode.kind();
        if inode.flags & FL_INLINE_DATA != 0
            || !matches!(kind, Kind::File | Kind::Dir | Kind::Symlink)
            || (kind == Kind::Symlink && inode.is_fast_symlink(self.sb.block_size, cluster))
        {
            return Ok(Vec::new());
        }
        let blocks = self.sb.blocks_count;
        let mut rd = |b: u64| self.block(b);
        let mut own = map::Owned::new(blocks, &mut rd);
        if inode.flags & FL_EXTENTS != 0 {
            own.extents(inode.iblock())?;
        } else {
            own.block_map(inode.iblock())?;
        }
        let mut runs = own.out;
        runs.sort_unstable();
        let bs = u64::from(self.sb.block_size);
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (s, l) in runs {
            let (s, e) = (s * bs, (s + l) * bs);
            match out.last_mut() {
                Some((ps, pl)) if *ps + *pl >= s => *pl = (*pl).max(e - *ps),
                _ => out.push((s, e - s)),
            }
        }
        Ok(out)
    }

    // ---- directories ----

    /// All entries of a directory as stored, including "." and "..".
    fn dir_raw(&mut self, ino: u32) -> Result<Vec<RawEntry>, Error> {
        let inode = self.inode(ino)?;
        if inode.kind() != Kind::Dir {
            return Err(Error::Invalid(format!("inode {ino} is not a directory")));
        }
        Self::refuse_encrypted(&inode, ino)?;
        let filetype = self.sb.incompat & sb::INCOMPAT_FILETYPE != 0;
        let bs = self.sb.block_size;
        let mut out = Vec::new();
        if inode.flags & FL_INLINE_DATA != 0 {
            let ib = inode.iblock();
            out.push(RawEntry { ino: le32(ib, 0), name: b"..".to_vec(), file_type: 2 });
            let mut ok = parse_dirents(&ib[4..], filetype, bs, &mut out);
            if let Some(t) = inode.inline_tail() {
                ok &= parse_dirents(t, filetype, bs, &mut out);
            }
            if !ok {
                self.warn(format!("directory {ino}: corrupt inline entries skipped"));
            }
            return Ok(out);
        }
        let bsz = u64::from(bs);
        let nblocks = inode.size.div_ceil(bsz);
        let mut buf = Vec::new();
        let mut l = 0;
        while l < nblocks {
            let run = self.map(&inode, l)?;
            let mut len = run.len.min(nblocks - l);
            if let Some(p) = run.phys {
                len = len.min(DIR_CHUNK);
                buf.resize((len * bsz) as usize, 0);
                self.read_bytes(p * bsz, &mut buf)?;
                for (k, blk) in buf.chunks_exact(bs as usize).enumerate() {
                    if !parse_dirents(blk, filetype, bs, &mut out) {
                        self.warn(format!("directory {ino} block {}: corrupt entries skipped", l + k as u64));
                    }
                }
            }
            l += len;
        }
        Ok(out)
    }

    /// A directory's entries, without "." and "..".
    pub fn read_dir(&mut self, ino: u32) -> Result<Vec<DirEntry>, Error> {
        let raw = self.dir_raw(ino)?;
        let typed = self.sb.incompat & sb::INCOMPAT_FILETYPE != 0;
        let mut out = Vec::with_capacity(raw.len());
        for e in raw {
            if e.name == b"." || e.name == b".." {
                continue;
            }
            let kind = match typed.then(|| kind_from_dirent(e.file_type & 0x0F)).flatten() {
                Some(k) => k,
                None => self.inode(e.ino).map(|i| i.kind()).unwrap_or(Kind::Unknown),
            };
            out.push(DirEntry { name: e.name, ino: e.ino, kind });
        }
        Ok(out)
    }

    /// The inode at `path` ("/a/b", relative to the root; symlinks are not
    /// followed). `None` if a component does not exist or is not a directory.
    pub fn lookup(&mut self, path: &str) -> Result<Option<u32>, Error> {
        let mut cur = Self::ROOT;
        for comp in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            if self.inode(cur)?.kind() != Kind::Dir {
                return Ok(None);
            }
            match self.dir_raw(cur)?.into_iter().find(|e| e.name == comp.as_bytes()) {
                Some(e) => cur = e.ino,
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }

    // ---- allocation ----

    /// Bitmap of blocks in use (bit i = block i, LSB first in each word),
    /// from the block bitmaps, for imaging the partition while skipping
    /// free space. Groups whose bitmap was never initialised
    /// (`BLOCK_UNINIT`) are computed like the kernel's
    /// `ext4_init_block_bitmap`. Blocks past the end of the filesystem are
    /// not used.
    pub fn used_blocks(&mut self) -> Result<Vec<u64>, Error> {
        let sbk = self.sb.clone();
        let total = sbk.blocks_count;
        let mut bits = vec![0u64; total.div_ceil(64) as usize];
        // The boot block before the first group (1 KiB blocks).
        if sbk.first_data_block > 0 {
            set_range(&mut bits, 0, u64::from(sbk.first_data_block), total);
        }
        let ratio = u64::from(sbk.cluster_ratio);
        let uninit = |g: &Group| sbk.has_group_csum() && g.flags & sb::BG_BLOCK_UNINIT != 0;
        let bs = sbk.block_size as usize;
        let mut buf = vec![0u8; bs];
        let groups = self.groups.clone();
        for (gi, g) in groups.iter().enumerate() {
            let gi = gi as u32;
            let first = sbk.group_first_block(gi);
            let n = sbk.blocks_in_group(gi);
            if uninit(g) {
                let meta = sbk.base_meta_blocks(gi).min(n);
                set_clusters(&mut bits, first, meta, ratio, total);
                continue;
            }
            if g.block_bitmap == 0 || g.block_bitmap >= total {
                self.warn(format!("group {gi}: block bitmap {} is out of range; counted as all used", g.block_bitmap));
                set_range(&mut bits, first, n, total);
                continue;
            }
            self.read_bytes(g.block_bitmap * bs as u64, &mut buf)?;
            let clusters = n.div_ceil(ratio).min(bs as u64 * 8);
            for c in 0..clusters {
                if buf[(c / 8) as usize] & (1 << (c % 8)) != 0 {
                    set_range(&mut bits, first + c * ratio, ratio, (first + n).min(total));
                }
            }
        }
        // Metadata of any group that lives inside an uninitialised group
        // (with flex_bg, one group's bitmaps and table can sit in another).
        if groups.iter().any(uninit) {
            let itb = (u64::from(sbk.inodes_per_group) * u64::from(sbk.inode_size)).div_ceil(bs as u64);
            let bpg = u64::from(sbk.blocks_per_group);
            let fdb = u64::from(sbk.first_data_block);
            let in_uninit = |b: u64| {
                b >= fdb && b < total && groups.get(((b - fdb) / bpg) as usize).is_some_and(uninit)
            };
            for g in &groups {
                for b in [g.block_bitmap, g.inode_bitmap] {
                    if in_uninit(b) {
                        set_clusters(&mut bits, b, 1, ratio, total);
                    }
                }
                for b in g.inode_table..g.inode_table.saturating_add(itb).min(total) {
                    if in_uninit(b) {
                        set_clusters(&mut bits, b, 1, ratio, total);
                    }
                }
            }
        }
        Ok(bits)
    }
}

/// Copy `src[offset..]` into `out`, zeroes past the end of `src`.
fn copy_zero_filled(src: &[u8], offset: u64, out: &mut [u8]) {
    let start = (offset.min(src.len() as u64)) as usize;
    let avail = &src[start..];
    let n = avail.len().min(out.len());
    out[..n].copy_from_slice(&avail[..n]);
    out[n..].fill(0);
}

/// Set bits `[start, start+len)`, clipped to `limit`.
fn set_range(bits: &mut [u64], start: u64, len: u64, limit: u64) {
    let end = start.saturating_add(len).min(limit);
    let mut b = start;
    while b < end {
        if b.is_multiple_of(64) && end - b >= 64 {
            bits[(b / 64) as usize] = !0;
            b += 64;
        } else {
            bits[(b / 64) as usize] |= 1 << (b % 64);
            b += 1;
        }
    }
}

/// Set whole clusters covering blocks `[start, start+len)`.
fn set_clusters(bits: &mut [u64], start: u64, len: u64, ratio: u64, limit: u64) {
    if len == 0 {
        return;
    }
    let s = start / ratio * ratio;
    let e = (start + len).div_ceil(ratio) * ratio;
    set_range(bits, s, e - s, limit);
}

/// The journal's blocks, read straight from the device (the kernel reads
/// the journal before anything is replayed, too).
struct JIo<'a> {
    dev: &'a mut dyn Device,
    /// (journal block, physical block, length), sorted.
    runs: Vec<(u64, u64, u64)>,
    bs: u64,
    len: u64,
}

impl JournalIo for JIo<'_> {
    fn blocks(&self) -> u64 {
        self.len
    }
    fn phys(&mut self, j: u64) -> Result<u64, Error> {
        let i = self.runs.partition_point(|r| r.0 <= j);
        match i.checked_sub(1).map(|i| self.runs[i]) {
            Some((l, p, n)) if j < l + n => Ok(p + (j - l)),
            _ => Err(Error::Corrupt(format!("journal block {j} is outside the journal"))),
        }
    }
    fn read(&mut self, j: u64) -> Result<Vec<u8>, Error> {
        let p = self.phys(j)?;
        let mut b = vec![0u8; self.bs as usize];
        self.dev.read_at(p * self.bs, &mut b)?;
        Ok(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_is_send() {
        fn send<T: Send>() {}
        send::<Fs>();
    }

    #[test]
    fn set_range_edges() {
        let mut bits = vec![0u64; 3];
        set_range(&mut bits, 60, 70, 150);
        assert_eq!(bits[0], 0xF000_0000_0000_0000);
        assert_eq!(bits[1], !0);
        assert_eq!(bits[2], 0x3);
        let mut bits = vec![0u64; 1];
        set_range(&mut bits, 10, 100, 20);
        assert_eq!(bits[0].count_ones(), 10);
    }

    #[test]
    fn zero_fill() {
        let mut out = [9u8; 6];
        copy_zero_filled(b"abcd", 2, &mut out);
        assert_eq!(&out, b"cd\0\0\0\0");
    }
}

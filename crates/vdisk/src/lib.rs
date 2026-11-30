//! Read `.vhd` and `.vhdx` virtual disks, with their checkpoint chains,
//! and find the partitions and file systems inside them.
//!
//! The disk files are opened read-only, normally from a shadow copy of the
//! host volume taken while the VM runs: what's read is then the disk as it
//! was at that instant, the way it would be after a sudden power cut. A
//! VHDX log that Hyper-V had not yet applied is applied in memory (see
//! [`vhdx`]); nothing is ever written to the files.
//!
//! [`Disk::open`] takes the path the user chose and a function that turns
//! an original path into the path to read it from (into the shadow copy).
//! Differencing disks (`.avhdx`, or a `.vhd` with a parent) are followed
//! to their parents through the paths they record, each checked against
//! the identity the child expects. [`newest_child`] finds the checkpoint
//! files built on a disk, so a job pointed at a base `.vhdx` still reads
//! what the VM writes now.

mod crc;
mod file;
mod layer;
pub mod lvm;
pub mod parts;
pub mod vhd;
pub mod vhdx;

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

pub use crate::file::HostFile;
pub use crate::layer::{Layer, ParentRef, Piece};
pub use crate::parts::{Fs, Layout, Part};

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The file isn't what it should be.
    Format(String),
    /// A parent disk can't be found or doesn't match.
    Parent(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Format(s) | Error::Parent(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

impl From<Error> for String {
    fn from(e: Error) -> String {
        e.to_string()
    }
}

/// Bytes that can be read at any offset; shared between threads.
pub trait ReadAt: Send + Sync {
    fn size(&self) -> u64;
    /// Fill all of `buf` from `offset`; bytes past the end read as zeroes.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

/// Turns a path as the disk files name it into the path to read it from.
pub type Resolve<'a> = &'a dyn Fn(&Path) -> Result<PathBuf, String>;

/// Is this the name of a disk file this crate reads?
pub fn is_disk_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["vhd", "vhdx", "avhd", "avhdx"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// One file of a chain.
pub struct Member {
    /// The path as the user or the child disk named it.
    pub path: PathBuf,
    pub layer: Box<dyn Layer>,
}

/// A virtual disk: its file, and its parents for a differencing disk
/// (the file chosen first, its parent next).
pub struct Disk {
    pub chain: Vec<Member>,
    size: u64,
    sector: u32,
}

/// Longest chain followed (Hyper-V allows 50 checkpoints).
const MAX_CHAIN: usize = 64;

fn open_layer(path: &Path) -> Result<Box<dyn Layer>, Error> {
    let file = HostFile::open(path).map_err(|e| Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display()))))?;
    if vhdx::is_vhdx(&file) {
        Ok(Box::new(vhdx::Vhdx::open(file)?))
    } else if vhd::is_vhd(&file) {
        Ok(Box::new(vhd::Vhd::open(file)?))
    } else {
        Err(Error::Format(format!("{}: not a VHD or VHDX file", path.display())))
    }
}

/// `base` joined with `rel`, `.` and `..` worked out.
fn join_clean(base: &Path, rel: &str) -> PathBuf {
    let rel = rel.trim_start_matches(r"\\?\");
    let rel = Path::new(rel);
    if rel.is_absolute() {
        return rel.to_path_buf();
    }
    let mut out = base.to_path_buf();
    for c in rel.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn same_id(a: &str, b: &str) -> bool {
    a.trim_matches(['{', '}']).eq_ignore_ascii_case(b.trim_matches(['{', '}']))
}

impl Disk {
    /// Open the disk file `path` and its parents. `resolve` maps each
    /// path (as recorded) to where to read it.
    pub fn open(path: &Path, resolve: Resolve) -> Result<Disk, Error> {
        let read = resolve(path).map_err(Error::Parent)?;
        let layer = open_layer(&read)?;
        let (size, sector) = (layer.size(), layer.sector_size());
        let mut chain = vec![Member { path: path.to_path_buf(), layer }];
        while let Some(p) = chain.last().expect("not empty").layer.parent().cloned() {
            if chain.len() >= MAX_CHAIN {
                return Err(Error::Parent(format!("{}: more than {MAX_CHAIN} disks in the chain", path.display())));
            }
            let child = &chain.last().expect("not empty").path;
            let dir = child.parent().unwrap_or(Path::new(""));
            let mut tried = Vec::new();
            let mut next = None;
            for cand in &p.paths {
                let orig = join_clean(dir, cand);
                if tried.contains(&orig) {
                    continue;
                }
                tried.push(orig.clone());
                let Ok(read) = resolve(&orig) else { continue };
                if !read.exists() {
                    continue;
                }
                let layer = open_layer(&read)?;
                if !same_id(&layer.identity(), &p.linkage) {
                    return Err(Error::Parent(format!(
                        "{} is not the parent {} was made from (it has changed since)",
                        orig.display(),
                        child.display()
                    )));
                }
                if layer.size() < size {
                    return Err(Error::Parent(format!("{} is smaller than its child", orig.display())));
                }
                if chain.iter().any(|m| m.path == orig) {
                    return Err(Error::Parent(format!("{}: the chain loops", orig.display())));
                }
                next = Some(Member { path: orig, layer });
                break;
            }
            match next {
                Some(m) => chain.push(m),
                None => {
                    let named = if p.paths.is_empty() { p.name.clone() } else { p.paths.join(", ") };
                    return Err(Error::Parent(format!("{}: its parent disk is missing ({named})", child.display())));
                }
            }
        }
        Ok(Disk { chain, size, sector })
    }

    /// Bytes per logical sector.
    pub fn sector_size(&self) -> u32 {
        self.sector
    }

    /// The files read, child first.
    pub fn files(&self) -> Vec<PathBuf> {
        self.chain.iter().map(|m| m.path.clone()).collect()
    }

    /// "dynamic VHDX", or "differencing VHDX (3 files)".
    pub fn describe(&self) -> String {
        let k = self.chain[0].layer.kind();
        if self.chain.len() > 1 { format!("{k} ({} files)", self.chain.len()) } else { k.to_string() }
    }

    fn read_layer(&self, level: usize, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let Some(m) = self.chain.get(level) else {
            buf.fill(0);
            return Ok(());
        };
        let lsize = m.layer.size();
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            if pos >= lsize {
                buf[done..].fill(0);
                break;
            }
            let want = ((buf.len() - done) as u64).min(lsize - pos);
            let (piece, n) = m.layer.map(pos, want)?;
            let n = n.clamp(1, want) as usize;
            let dst = &mut buf[done..done + n];
            match piece {
                Piece::Data(at) => m.layer.file().read_at(at, dst)?,
                Piece::Zero => dst.fill(0),
                Piece::Parent => self.read_layer(level + 1, pos, dst)?,
            }
            done += n;
        }
        Ok(())
    }

    /// The disk's bytes that are certainly zero (stored nowhere in the
    /// chain), as merged `[start, end)` ranges, for skipping them.
    pub fn holes(&self) -> io::Result<Vec<(u64, u64)>> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        self.holes_from(0, 0, self.size, &mut out)?;
        Ok(out)
    }

    fn holes_from(&self, level: usize, start: u64, end: u64, out: &mut Vec<(u64, u64)>) -> io::Result<()> {
        let Some(m) = self.chain.get(level) else {
            push_range(out, start, end);
            return Ok(());
        };
        let mut pos = start;
        while pos < end {
            let (piece, n) = m.layer.map(pos, end - pos)?;
            let n = n.clamp(1, end - pos);
            match piece {
                Piece::Data(_) => {}
                Piece::Zero => push_range(out, pos, pos + n),
                Piece::Parent => self.holes_from(level + 1, pos, pos + n, out)?,
            }
            pos += n;
        }
        Ok(())
    }
}

fn push_range(out: &mut Vec<(u64, u64)>, a: u64, b: u64) {
    if let Some(last) = out.last_mut()
        && last.1 == a
    {
        last.1 = b;
        return;
    }
    out.push((a, b));
}

impl ReadAt for Disk {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_layer(0, offset, buf)
    }
}

/// The checkpoint files in `path`'s folder built on it, newest last: the
/// chain from `path` to the most recently written disk that has it as an
/// ancestor. Empty when nothing in the folder builds on it. Only that one
/// folder is looked at (Hyper-V keeps checkpoints next to the disk).
pub fn newest_child(path: &Path, resolve: Resolve) -> Result<Vec<PathBuf>, Error> {
    let Some(dir) = path.parent() else { return Ok(Vec::new()) };
    let read_dir = resolve(dir).map_err(Error::Parent)?;
    let Ok(rd) = std::fs::read_dir(&read_dir) else { return Ok(Vec::new()) };
    // Every differencing disk in the folder: its path, its parent's identity, when it was written.
    struct Cand {
        path: PathBuf,
        id: String,
        parent: String,
        modified: std::time::SystemTime,
    }
    let mut cands = Vec::new();
    for e in rd.flatten() {
        let p = dir.join(e.file_name());
        if !is_disk_file(&p) || p == path {
            continue;
        }
        let Ok(layer) = open_layer(&e.path()) else { continue };
        let Some(parent) = layer.parent() else { continue };
        let modified = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        cands.push(Cand { path: p, id: layer.identity(), parent: parent.linkage.clone(), modified });
    }
    let me = open_layer(&resolve(path).map_err(Error::Parent)?)?.identity();
    // Walk down: children of what we have, until there are none.
    let mut best: Vec<PathBuf> = Vec::new();
    let mut frontier: Vec<(String, Vec<PathBuf>)> = vec![(me, Vec::new())];
    let mut newest = std::time::UNIX_EPOCH;
    let mut steps = 0;
    while let Some((id, trail)) = frontier.pop() {
        steps += 1;
        if steps > 10_000 {
            break;
        }
        for c in cands.iter().filter(|c| same_id(&c.parent, &id)) {
            if trail.contains(&c.path) {
                continue;
            }
            let mut t = trail.clone();
            t.push(c.path.clone());
            if c.modified >= newest {
                newest = c.modified;
                best = t.clone();
            }
            frontier.push((c.id.clone(), t));
        }
    }
    Ok(best)
}

/// A stretch of a [`ReadAt`]: a partition of a disk.
pub struct Slice<R> {
    pub inner: R,
    pub start: u64,
    pub len: u64,
}

impl<R: ReadAt> ReadAt for Slice<R> {
    fn size(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset >= self.len {
            buf.fill(0);
            return Ok(());
        }
        let n = (buf.len() as u64).min(self.len - offset) as usize;
        self.inner.read_at(self.start + offset, &mut buf[..n])?;
        buf[n..].fill(0);
        Ok(())
    }
}

impl<R: ReadAt + ?Sized> ReadAt for std::sync::Arc<R> {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_at(offset, buf)
    }
}

impl<R: ReadAt + ?Sized> ReadAt for Box<R> {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_at(offset, buf)
    }
}

/// A [`ReadAt`] as a `Read + Seek` stream, for code that reads streams
/// (partition imaging, the `ntfs` crate).
pub struct Cursor<R> {
    pub inner: R,
    pub pos: u64,
}

impl<R: ReadAt> Cursor<R> {
    pub fn new(inner: R) -> Cursor<R> {
        Cursor { inner, pos: 0 }
    }
}

impl<R: ReadAt> io::Read for Cursor<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.inner.size();
        if self.pos >= size {
            return Ok(0);
        }
        let n = (buf.len() as u64).min(size - self.pos) as usize;
        self.inner.read_at(self.pos, &mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: ReadAt> io::Seek for Cursor<R> {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        let size = self.inner.size() as i128;
        let p = match to {
            io::SeekFrom::Start(n) => n as i128,
            io::SeekFrom::End(n) => size + n as i128,
            io::SeekFrom::Current(n) => self.pos as i128 + n as i128,
        };
        if p < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

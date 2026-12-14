//! Pack files: many chunks stored back to back in one big file.
//!
//! A drive (USB especially) is slow at creating, flushing and renaming
//! files, so storing each ~1 MiB chunk as its own file made a large backup
//! hundreds of thousands of small writes. Chunks are now appended to a pack
//! of up to [`PACK_TARGET`] bytes in `packs\`, flushed once when it is full.
//!
//! Each pack `<name>.pack` has an index `<name>.idx` listing the chunks in
//! it. The pack is written as `<name>.tmp`, flushed, renamed to `.pack`, and
//! only then is its index written (atomically). So after a crash a pack is
//! either listed by a complete index or is left over and removed by the next
//! clean-up; an index never names data that isn't on disk.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, IoCtx, Result};
use crate::snapshot::ChunkId;

/// A pack is closed once it holds this much.
pub const PACK_TARGET: u64 = 512 << 20;

const IDX_MAGIC: &[u8; 8] = b"BTUPIDX1";
const ENTRY: usize = 32 + 8 + 4;

/// Where one chunk sits in a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub id: ChunkId,
    pub offset: u64,
    pub len: u32,
}

pub fn pack_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.pack"))
}

pub fn idx_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.idx"))
}

/// A new pack name, unique enough to never meet another.
fn new_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = format!(
        "{}|{}|{}",
        crate::repo::now_ns(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    blake3::hash(seed.as_bytes()).to_hex()[..32].to_string()
}

/// Write an index: magic, count, entries, then a BLAKE3 hash of all that.
pub fn write_index(dir: &Path, name: &str, entries: &[Entry]) -> Result<()> {
    let mut b = Vec::with_capacity(12 + entries.len() * ENTRY + 32);
    b.extend_from_slice(IDX_MAGIC);
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in entries {
        b.extend_from_slice(&e.id.0);
        b.extend_from_slice(&e.offset.to_le_bytes());
        b.extend_from_slice(&e.len.to_le_bytes());
    }
    let h = blake3::hash(&b);
    b.extend_from_slice(h.as_bytes());
    crate::repo::write_atomic(&idx_path(dir, name), &b)
}

pub fn read_index(path: &Path) -> Result<Vec<Entry>> {
    let b = fs::read(path).ctx(path)?;
    let bad = |why: &str| Error::Corrupt(format!("pack index {}: {why}", path.display()));
    if b.len() < 12 + 32 || &b[..8] != IDX_MAGIC {
        return Err(bad("bad header"));
    }
    let (body, hash) = b.split_at(b.len() - 32);
    if blake3::hash(body).as_bytes() != hash {
        return Err(bad("content does not match its hash"));
    }
    let n = u32::from_le_bytes(body[8..12].try_into().expect("4 bytes")) as usize;
    if body.len() != 12 + n * ENTRY {
        return Err(bad("wrong length"));
    }
    Ok(body[12..]
        .chunks_exact(ENTRY)
        .map(|e| Entry {
            id: ChunkId(e[..32].try_into().expect("32 bytes")),
            offset: u64::from_le_bytes(e[32..40].try_into().expect("8 bytes")),
            len: u32::from_le_bytes(e[40..44].try_into().expect("4 bytes")),
        })
        .collect())
}

/// Read `len` bytes at `offset` of an open pack.
pub fn read_at(f: &mut File, path: &Path, offset: u64, len: u32) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(offset)).ctx(path)?;
    f.read_exact(&mut buf).ctx(path)?;
    Ok(buf)
}

/// The pack being filled.
struct Open {
    name: String,
    tmp: PathBuf,
    file: File,
    len: u64,
    entries: Vec<Entry>,
}

/// Appends stored objects to packs, closing each when it is full.
pub struct PackWriter {
    dir: PathBuf,
    target: u64,
    open: Option<Open>,
    /// Packs closed (flushed and indexed) so far.
    pub closed: Vec<(String, Vec<Entry>)>,
}

impl PackWriter {
    pub fn new(dir: &Path) -> PackWriter {
        PackWriter::with_target(dir, PACK_TARGET)
    }

    pub fn with_target(dir: &Path, target: u64) -> PackWriter {
        PackWriter { dir: dir.to_path_buf(), target, open: None, closed: Vec::new() }
    }

    /// Append one stored object (an encoded chunk).
    pub fn add(&mut self, id: ChunkId, obj: &[u8]) -> Result<()> {
        if self.open.is_none() {
            fs::create_dir_all(&self.dir).ctx(&self.dir)?;
            let name = new_name();
            let tmp = self.dir.join(format!("{name}.tmp"));
            let file = File::create(&tmp).ctx(&tmp)?;
            self.open = Some(Open { name, tmp, file, len: 0, entries: Vec::new() });
        }
        let o = self.open.as_mut().expect("just opened");
        o.file.write_all(obj).ctx(&o.tmp)?;
        o.entries.push(Entry { id, offset: o.len, len: obj.len() as u32 });
        o.len += obj.len() as u64;
        if o.len >= self.target {
            self.close()?;
        }
        Ok(())
    }

    /// Flush the open pack to the device, name it and write its index.
    pub fn close(&mut self) -> Result<()> {
        let Some(o) = self.open.take() else { return Ok(()) };
        o.file.sync_all().ctx(&o.tmp)?;
        drop(o.file);
        let path = pack_path(&self.dir, &o.name);
        fs::rename(&o.tmp, &path).ctx(&path)?;
        write_index(&self.dir, &o.name, &o.entries)?;
        self.closed.push((o.name, o.entries));
        Ok(())
    }
}

impl Drop for PackWriter {
    /// A pack never closed (after an error) is left as a temporary file for
    /// the next clean-up; try to remove it now.
    fn drop(&mut self) {
        if let Some(o) = self.open.take() {
            drop(o.file);
            let _ = fs::remove_file(&o.tmp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_close_when_full_and_index_round_trips() {
        let dir = std::env::temp_dir().join(format!("btu-pack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut w = PackWriter::with_target(&dir, 100);
        for i in 0..5u8 {
            let data = vec![i; 40];
            w.add(ChunkId::of(&data), &data).unwrap();
        }
        w.close().unwrap();
        // 40+40+40 closes the first, then 40+40.
        assert_eq!(w.closed.len(), 2);
        assert_eq!(w.closed[0].1.len(), 3);
        for (name, entries) in &w.closed {
            assert_eq!(&read_index(&idx_path(&dir, name)).unwrap(), entries);
            let p = pack_path(&dir, name);
            let mut f = File::open(&p).unwrap();
            for e in entries {
                let b = read_at(&mut f, &p, e.offset, e.len).unwrap();
                assert_eq!(ChunkId::of(&b), e.id);
            }
        }
        // A damaged index is refused.
        let ip = idx_path(&dir, &w.closed[0].0);
        let mut b = fs::read(&ip).unwrap();
        b[20] ^= 1;
        fs::write(&ip, b).unwrap();
        assert!(read_index(&ip).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

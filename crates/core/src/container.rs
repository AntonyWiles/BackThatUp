//! Single-file partition image container (`.btuimg`).
//!
//! One image run writes one file, front to back, and flushes it to the
//! device once at the end. Blocks are compressed on every core but written
//! in offset order, so the file is a plain sequential stream.
//!
//! ```text
//! offset   size     field
//! 0        64       header: magic "BTUIMG\r\n", version u32, block size u32,
//!                   partition size u64, reserved
//! 64       ...      one object envelope (see `object`) per stored block,
//!                   in offset order
//! ...      56 × n   index: offset u64, length u32, stored u32, position u64,
//!                   BLAKE3 of the raw block (32), little-endian
//! ...      ...      metadata: the snapshot JSON, so the file stands alone
//! end-64   64       trailer: magic "BTUIMGIX", index position u64, block
//!                   count u64, metadata position u64, metadata length u64,
//!                   first 24 bytes of BLAKE3(index ‖ metadata)
//! ```
//!
//! Gaps between blocks are zeroes (free space, excluded files, zero blocks).
//! The file is written as `<name>.tmp` and renamed when complete, so a file
//! under its real name always has its index.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::error::{Error, IoCtx, Result};
use crate::object::{self, Compression};
use crate::snapshot::Snapshot;

pub const EXTENSION: &str = "btuimg";

const MAGIC: &[u8; 8] = b"BTUIMG\r\n";
const TRAILER_MAGIC: &[u8; 8] = b"BTUIMGIX";
const VERSION: u32 = 1;
const HEADER: u64 = 64;
const TRAILER: u64 = 64;
const ENTRY: usize = 56;
/// Large sequential writes and reads: few round trips on a network share.
const IO_BUF: usize = 8 << 20;

/// Where one stored block is in the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    /// Byte offset within the partition.
    pub offset: u64,
    /// Raw length of the block.
    pub length: u32,
    /// Bytes it takes in the file (object envelope included).
    pub stored: u32,
    /// Position of the envelope in the file.
    pub pos: u64,
    /// BLAKE3 of the raw block.
    pub hash: [u8; 32],
}

impl IndexEntry {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.length.to_le_bytes());
        out.extend_from_slice(&self.stored.to_le_bytes());
        out.extend_from_slice(&self.pos.to_le_bytes());
        out.extend_from_slice(&self.hash);
    }

    fn decode(b: &[u8]) -> IndexEntry {
        let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().expect("4 bytes"));
        IndexEntry {
            offset: u64_at(0),
            length: u32_at(8),
            stored: u32_at(12),
            pos: u64_at(16),
            hash: b[24..56].try_into().expect("32 bytes"),
        }
    }
}

struct Work {
    seq: u64,
    offset: u64,
    data: Vec<u8>,
}

struct Packed {
    seq: u64,
    offset: u64,
    length: u32,
    hash: [u8; 32],
    obj: Vec<u8>,
}

type IoResult = Result<(BufWriter<File>, Vec<IndexEntry>, u64)>;

/// Writes a container: hand it blocks in offset order with [`push`], then
/// [`finish`]. Dropped unfinished, it deletes its temporary file.
///
/// [`push`]: ContainerWriter::push
/// [`finish`]: ContainerWriter::finish
pub struct ContainerWriter {
    path: PathBuf,
    tmp: PathBuf,
    tx: Option<SyncSender<Work>>,
    workers: Vec<JoinHandle<()>>,
    io: Option<JoinHandle<IoResult>>,
    written: Arc<AtomicU64>,
    seq: u64,
    done: bool,
}

impl ContainerWriter {
    /// Start writing `path`. Refuses if it already exists.
    pub fn create(
        path: &Path,
        compression: Compression,
        block_size: u32,
        total_bytes: u64,
    ) -> Result<ContainerWriter> {
        if path.exists() {
            return Err(Error::Invalid(format!("{} already exists", path.display())));
        }
        let tmp = path.with_extension("tmp");
        let file = File::create(&tmp).ctx(&tmp)?;
        let mut w = BufWriter::with_capacity(IO_BUF, file);
        let mut header = Vec::with_capacity(HEADER as usize);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&VERSION.to_le_bytes());
        header.extend_from_slice(&block_size.to_le_bytes());
        header.extend_from_slice(&total_bytes.to_le_bytes());
        header.resize(HEADER as usize, 0);
        w.write_all(&header).ctx(&tmp)?;

        // Leave one core for the thread reading the volume.
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .saturating_sub(1)
            .clamp(1, 16);
        let (tx, rx) = sync_channel::<Work>(n * 2);
        let (done_tx, done_rx) = sync_channel::<Packed>(n * 4);
        let rx = Arc::new(Mutex::new(rx));
        let workers = (0..n)
            .map(|_| {
                let rx = Arc::clone(&rx);
                let done_tx = done_tx.clone();
                std::thread::spawn(move || pack_blocks(&rx, &done_tx, compression))
            })
            .collect();
        drop(done_tx);
        let written = Arc::new(AtomicU64::new(HEADER));
        let io = {
            let written = Arc::clone(&written);
            let tmp = tmp.clone();
            std::thread::spawn(move || write_in_order(w, &tmp, done_rx, &written))
        };
        Ok(ContainerWriter {
            path: path.to_path_buf(),
            tmp,
            tx: Some(tx),
            workers,
            io: Some(io),
            written,
            seq: 0,
            done: false,
        })
    }

    /// Bytes written to the file so far.
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// Queue the block at `offset`. Blocks must come in increasing offset
    /// order. A write error comes back from this or a later call.
    pub fn push(&mut self, offset: u64, data: Vec<u8>) -> Result<()> {
        let work = Work {
            seq: self.seq,
            offset,
            data,
        };
        self.seq += 1;
        let tx = self.tx.as_ref().expect("writer still open");
        if tx.send(work).is_err() {
            // The writing thread stopped, so the workers did too: say why.
            return Err(self.stop().err().unwrap_or_else(|| {
                Error::Invalid("the image writer stopped".into())
            }));
        }
        Ok(())
    }

    /// Wait for every thread; the file and index the writing thread had.
    fn stop(&mut self) -> IoResult {
        self.tx = None;
        let mut crashed = false;
        for t in self.workers.drain(..) {
            crashed |= t.join().is_err();
        }
        let r = match self.io.take() {
            Some(t) => t
                .join()
                .unwrap_or_else(|_| Err(Error::Invalid("the image writer crashed".into()))),
            None => Err(Error::Invalid("the image writer already stopped".into())),
        };
        if crashed && r.is_ok() {
            return Err(Error::Invalid("an image compression thread crashed".into()));
        }
        r
    }

    /// Write the index and `meta`, flush to the device and give the file its
    /// real name. Returns the file's size.
    pub fn finish(mut self, meta: &[u8]) -> Result<u64> {
        let (mut w, index, pos) = self.stop()?;
        let mut tail = Vec::with_capacity(index.len() * ENTRY + meta.len());
        for e in &index {
            e.encode(&mut tail);
        }
        tail.extend_from_slice(meta);
        let hash = blake3::hash(&tail);
        let mut trailer = Vec::with_capacity(TRAILER as usize);
        trailer.extend_from_slice(TRAILER_MAGIC);
        trailer.extend_from_slice(&pos.to_le_bytes());
        trailer.extend_from_slice(&(index.len() as u64).to_le_bytes());
        trailer.extend_from_slice(&(pos + (index.len() * ENTRY) as u64).to_le_bytes());
        trailer.extend_from_slice(&(meta.len() as u64).to_le_bytes());
        trailer.extend_from_slice(&hash.as_bytes()[..24]);
        w.write_all(&tail).ctx(&self.tmp)?;
        w.write_all(&trailer).ctx(&self.tmp)?;
        let f = w.into_inner().map_err(|e| Error::io(&self.tmp, e.into_error()))?;
        f.sync_all().ctx(&self.tmp)?;
        drop(f);
        fs::rename(&self.tmp, &self.path).ctx(&self.path)?;
        self.done = true;
        Ok(pos + tail.len() as u64 + TRAILER)
    }
}

impl Drop for ContainerWriter {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.stop();
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

fn pack_blocks(rx: &Mutex<Receiver<Work>>, done: &SyncSender<Packed>, compression: Compression) {
    loop {
        // The lock is held only while waiting for the next block.
        let work = rx.lock().expect("image queue").recv();
        let Ok(w) = work else { break };
        let packed = Packed {
            seq: w.seq,
            offset: w.offset,
            length: w.data.len() as u32,
            hash: *blake3::hash(&w.data).as_bytes(),
            obj: object::encode(&w.data, compression),
        };
        if done.send(packed).is_err() {
            break;
        }
    }
}

/// Write packed blocks in the order they were pushed.
fn write_in_order(
    mut w: BufWriter<File>,
    tmp: &Path,
    rx: Receiver<Packed>,
    written: &AtomicU64,
) -> IoResult {
    let mut pending: BTreeMap<u64, Packed> = BTreeMap::new();
    let mut next = 0u64;
    let mut pos = HEADER;
    let mut index = Vec::new();
    for p in rx {
        pending.insert(p.seq, p);
        while let Some(p) = pending.remove(&next) {
            w.write_all(&p.obj).ctx(tmp)?;
            index.push(IndexEntry {
                offset: p.offset,
                length: p.length,
                stored: p.obj.len() as u32,
                pos,
                hash: p.hash,
            });
            pos += p.obj.len() as u64;
            written.store(pos, Ordering::Relaxed);
            next += 1;
        }
    }
    if !pending.is_empty() {
        return Err(Error::Invalid("image blocks went missing while writing".into()));
    }
    Ok((w, index, pos))
}

/// An open container: its index and metadata, and its blocks on demand.
pub struct ContainerReader {
    path: PathBuf,
    file: BufReader<File>,
    /// Where `file` is positioned, so reading in order never seeks.
    at: u64,
    pub block_size: u32,
    pub total_bytes: u64,
    pub index: Vec<IndexEntry>,
    meta: Vec<u8>,
}

impl ContainerReader {
    pub fn open(path: &Path) -> Result<ContainerReader> {
        let bad = |why: &str| Error::Corrupt(format!("{}: {why}", path.display()));
        let mut f = File::open(path).ctx(path)?;
        let len = f.metadata().ctx(path)?.len();
        if len < HEADER + TRAILER {
            return Err(bad("too short to be an image file"));
        }
        let mut header = [0u8; HEADER as usize];
        f.read_exact(&mut header).ctx(path)?;
        if &header[..8] != MAGIC {
            return Err(bad("not a BackThatUp image file"));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().expect("4 bytes"));
        if version != VERSION {
            return Err(bad(&format!("image format {version} is not supported")));
        }
        let block_size = u32::from_le_bytes(header[12..16].try_into().expect("4 bytes"));
        let total_bytes = u64::from_le_bytes(header[16..24].try_into().expect("8 bytes"));

        let mut trailer = [0u8; TRAILER as usize];
        f.seek(SeekFrom::Start(len - TRAILER)).ctx(path)?;
        f.read_exact(&mut trailer).ctx(path)?;
        if &trailer[..8] != TRAILER_MAGIC {
            return Err(bad("the index is missing (the file is incomplete)"));
        }
        let u64_at = |i: usize| u64::from_le_bytes(trailer[i..i + 8].try_into().expect("8 bytes"));
        let (index_pos, count, meta_pos, meta_len) = (u64_at(8), u64_at(16), u64_at(24), u64_at(32));
        let index_len = count.checked_mul(ENTRY as u64).ok_or_else(|| bad("bad index size"))?;
        if index_pos < HEADER
            || index_pos.checked_add(index_len) != Some(meta_pos)
            || meta_pos.checked_add(meta_len) != Some(len - TRAILER)
        {
            return Err(bad("the index does not fit the file"));
        }
        let mut tail = vec![0u8; (index_len + meta_len) as usize];
        f.seek(SeekFrom::Start(index_pos)).ctx(path)?;
        f.read_exact(&mut tail).ctx(path)?;
        if blake3::hash(&tail).as_bytes()[..24] != trailer[40..64] {
            return Err(bad("the index is damaged"));
        }
        let index: Vec<IndexEntry> = tail[..index_len as usize]
            .as_chunks::<ENTRY>()
            .0
            .iter()
            .map(|c| IndexEntry::decode(c))
            .collect();
        if index
            .iter()
            .any(|e| e.pos < HEADER || e.pos + u64::from(e.stored) > index_pos)
        {
            return Err(bad("the index points outside the file"));
        }
        let meta = tail.split_off(index_len as usize);
        f.seek(SeekFrom::Start(HEADER)).ctx(path)?;
        Ok(ContainerReader {
            path: path.to_path_buf(),
            file: BufReader::with_capacity(IO_BUF, f),
            at: HEADER,
            block_size,
            total_bytes,
            index,
            meta,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The snapshot the image was written with.
    pub fn snapshot(&self) -> Result<Snapshot> {
        serde_json::from_slice(&self.meta)
            .map_err(|e| Error::Corrupt(format!("{}: metadata: {e}", self.path.display())))
    }

    /// Read block `i` of the index, checking its length and hash.
    pub fn read_block(&mut self, i: usize) -> Result<Vec<u8>> {
        let e = self.index[i];
        if self.at != e.pos {
            self.file.seek(SeekFrom::Start(e.pos)).ctx(&self.path)?;
        }
        let mut obj = vec![0u8; e.stored as usize];
        let r = self.file.read_exact(&mut obj);
        self.at = e.pos + u64::from(e.stored);
        if let Err(err) = r {
            // Position unknown after a failed read.
            self.at = u64::MAX;
            return Err(Error::io(&self.path, err));
        }
        let what = || format!("{}: block at offset {:#x}", self.path.display(), e.offset);
        let data = object::decode(&obj).map_err(|err| Error::Corrupt(format!("{}: {err}", what())))?;
        if data.len() != e.length as usize {
            return Err(Error::Corrupt(format!(
                "{}: decoded {} bytes, expected {}",
                what(),
                data.len(),
                e.length
            )));
        }
        if blake3::hash(&data).as_bytes() != &e.hash {
            return Err(Error::Corrupt(format!("{}: content does not match its hash", what())));
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("btu-container-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn block(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(seed).wrapping_add(seed)).collect()
    }

    #[test]
    fn writes_and_reads_back_in_order() {
        let d = temp("rt");
        let p = d.join("a.btuimg");
        let mut w = ContainerWriter::create(&p, Compression::Fast, 4096, 1 << 20).unwrap();
        let blocks: Vec<(u64, Vec<u8>)> =
            (0..200u64).map(|i| (i * 8192, block(i as u8 | 1, 4096))).collect();
        for (o, b) in &blocks {
            w.push(*o, b.clone()).unwrap();
        }
        assert!(!p.exists(), "real name only once complete");
        let size = w.finish(b"{\"meta\":1}").unwrap();
        assert_eq!(fs::metadata(&p).unwrap().len(), size);
        assert!(!p.with_extension("tmp").exists());

        let mut r = ContainerReader::open(&p).unwrap();
        assert_eq!((r.block_size, r.total_bytes), (4096, 1 << 20));
        assert_eq!(r.index.len(), blocks.len());
        assert_eq!(r.meta, b"{\"meta\":1}");
        for (i, (o, b)) in blocks.iter().enumerate() {
            assert_eq!(r.index[i].offset, *o);
            assert_eq!(&r.read_block(i).unwrap(), b);
        }
        // Out of order reads seek.
        assert_eq!(r.read_block(3).unwrap(), blocks[3].1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn detects_damage_and_incomplete_files() {
        let d = temp("dmg");
        let p = d.join("a.btuimg");
        let mut w = ContainerWriter::create(&p, Compression::None, 4096, 8192).unwrap();
        w.push(0, block(3, 4096)).unwrap();
        w.push(4096, block(5, 4096)).unwrap();
        w.finish(b"{}").unwrap();

        let mut raw = fs::read(&p).unwrap();
        raw[(HEADER + 100) as usize] ^= 0xFF;
        fs::write(&p, &raw).unwrap();
        let mut r = ContainerReader::open(&p).unwrap();
        assert!(r.read_block(0).is_err());
        assert!(r.read_block(1).is_ok());

        raw.truncate(raw.len() - 10);
        fs::write(&p, &raw).unwrap();
        assert!(ContainerReader::open(&p).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unfinished_writer_leaves_nothing() {
        let d = temp("drop");
        let p = d.join("a.btuimg");
        let mut w = ContainerWriter::create(&p, Compression::Fast, 4096, 8192).unwrap();
        w.push(0, block(7, 4096)).unwrap();
        drop(w);
        assert!(!p.exists());
        assert!(!p.with_extension("tmp").exists());
        let _ = fs::remove_dir_all(&d);
    }
}

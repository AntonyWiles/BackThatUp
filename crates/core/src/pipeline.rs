//! Restores read a backup's blocks in order on one thread and decode them
//! (decompress, check the hash) on worker threads, handing them on in
//! order, so reading, decoding and writing all go on at once.
//!
//! A [`BlockSource`] says where block `i` comes from with
//! [`BlockSource::fetch`]: one or more backup blocks as stored (or just
//! where they are stored) and which parts of them go where. Reading what
//! is not read yet and decoding happen later, on a worker, so several
//! reads are under way at once: a backup on a network share or an SSD
//! gives far more with a queue than one read at a time.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, mpsc};

use crate::error::{Error, Result};
use crate::object;
use crate::partition::BlockSource;

/// Reads stored bytes; shared by the workers, so it must take reads from
/// several threads at once.
pub trait Load: Send + Sync {
    fn load(&self, pos: u64, len: u32) -> Result<Vec<u8>>;
}

/// A stored block's bytes: read already, or where to read them.
pub enum Obj {
    Bytes(Vec<u8>),
    At(Arc<dyn Load>, u64, u32),
}

/// A backup block as stored: still compressed.
pub struct Stored {
    /// Where it is in the backup; the same block always has the same key.
    pub key: u64,
    pub obj: Obj,
    pub length: u32,
    /// BLAKE3 of the raw block.
    pub hash: [u8; 32],
    /// Names the block in errors ("<file>: block at partition offset 0x..").
    pub what: String,
}

impl Stored {
    /// Decompress and check length and hash.
    pub fn decode(&self) -> Result<Vec<u8>> {
        let bad = |why: String| Error::Corrupt(format!("{}: {why}", self.what));
        // Only a check that fails says the backup is damaged: a read that
        // fails or running out of memory says so, with the block named.
        let pass = |e: Error| match e {
            Error::Corrupt(m) => bad(m),
            e => Error::Invalid(format!("{}: {e}", self.what)),
        };
        let read;
        let obj = match &self.obj {
            Obj::Bytes(b) => b.as_slice(),
            Obj::At(l, pos, len) => {
                read = l.load(*pos, *len).map_err(pass)?;
                read.as_slice()
            }
        };
        let data = object::decode(obj).map_err(pass)?;
        if data.len() != self.length as usize {
            return Err(bad(format!("decoded {} bytes, expected {}", data.len(), self.length)));
        }
        if blake3::hash(&data).as_bytes() != &self.hash {
            return Err(bad("content does not match its hash".into()));
        }
        Ok(data)
    }
}

/// Where a piece of a block comes from.
pub enum PieceSrc {
    /// Bytes ready to use.
    Plain(Arc<Vec<u8>>),
    /// A stored block, to decode.
    Stored(Arc<Stored>),
}

/// `n` bytes from `skip` into the source, put at `at` in the block.
pub struct Piece {
    pub at: usize,
    pub from: PieceSrc,
    pub skip: usize,
    pub n: usize,
}

/// A block to put together: `len` bytes, zero where no piece lands, later
/// pieces over earlier ones.
pub struct Fetched {
    pub len: usize,
    pub pieces: Vec<Piece>,
}

impl Fetched {
    /// A block already read and checked.
    pub fn ready(data: Vec<u8>) -> Fetched {
        let n = data.len();
        Fetched { len: n, pieces: vec![Piece { at: 0, from: PieceSrc::Plain(Arc::new(data)), skip: 0, n }] }
    }

    /// One stored block, whole.
    pub fn stored(s: Stored) -> Fetched {
        let n = s.length as usize;
        Fetched { len: n, pieces: vec![Piece { at: 0, from: PieceSrc::Stored(Arc::new(s)), skip: 0, n }] }
    }

    /// Put the block together, decoding what is stored. Blocks decoded for
    /// pieces go through `cache`, as the next blocks often need them too.
    pub fn assemble(self, cache: Option<&Cache>) -> Result<Vec<u8>> {
        if let [p] = self.pieces.as_slice()
            && p.at == 0
            && p.skip == 0
            && p.n == self.len
        {
            match &p.from {
                PieceSrc::Stored(s) if s.length as usize == p.n => return s.decode(),
                PieceSrc::Plain(b) if b.len() == p.n => {
                    let Some(Piece { from: PieceSrc::Plain(b), .. }) = self.pieces.into_iter().next() else {
                        unreachable!()
                    };
                    return Ok(Arc::try_unwrap(b).unwrap_or_else(|b| (*b).clone()));
                }
                _ => {}
            }
        }
        let mut buf = vec![0u8; self.len];
        // Pieces of one block often share a stored block. Only the last few
        // are kept here: a block of a shrunk volume can be put together from
        // hundreds of stored blocks, and keeping them all, on every worker,
        // ran a recovery system with no page file out of memory. Older ones
        // come back from the shared cache.
        let mut local: VecDeque<(u64, Arc<Vec<u8>>)> = VecDeque::new();
        for p in self.pieces {
            let src = match p.from {
                PieceSrc::Plain(b) => b,
                PieceSrc::Stored(s) => match local.iter().find(|l| l.0 == s.key) {
                    Some(l) => l.1.clone(),
                    None => {
                        let d = match cache {
                            Some(c) => c.get_or_decode(&s)?,
                            None => Arc::new(s.decode()?),
                        };
                        local.push_front((s.key, d.clone()));
                        local.truncate(LOCAL);
                        d
                    }
                },
            };
            if p.skip + p.n > src.len() || p.at + p.n > self.len {
                return Err(Error::Corrupt(format!(
                    "a piece of {} bytes at {} does not fit a block of {} bytes",
                    p.n, p.at, self.len
                )));
            }
            buf[p.at..p.at + p.n].copy_from_slice(&src[p.skip..p.skip + p.n]);
        }
        Ok(buf)
    }
}

/// Stored blocks one worker keeps decoded while putting a block together.
const LOCAL: usize = 4;

/// The last few blocks decoded for pieces, shared by the workers.
pub struct Cache {
    cap: usize,
    items: Mutex<VecDeque<(u64, Arc<Vec<u8>>)>>,
}

impl Cache {
    pub fn new(cap: usize) -> Cache {
        Cache { cap, items: Mutex::new(VecDeque::new()) }
    }

    fn get(&self, key: u64) -> Option<Arc<Vec<u8>>> {
        let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
        let i = items.iter().position(|x| x.0 == key)?;
        let item = items.remove(i)?;
        let d = item.1.clone();
        items.push_front(item);
        Some(d)
    }

    fn get_or_decode(&self, s: &Stored) -> Result<Arc<Vec<u8>>> {
        if let Some(d) = self.get(s.key) {
            return Ok(d);
        }
        let d = Arc::new(s.decode()?);
        let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if !items.iter().any(|x| x.0 == s.key) {
            items.push_front((s.key, d.clone()));
            items.truncate(self.cap);
        }
        Ok(d)
    }
}

/// A partition being read that can say where a stretch of it is stored,
/// so a block made of pieces of it ([`crate::ntfsresize::Shrunk`]) can be
/// decoded on a worker. By default the stretch is read right away.
pub trait Pieces: Read + Seek {
    /// Add the pieces for `len` bytes at partition offset `pos`, to land
    /// at `at` in a block, to `out`. Bytes no piece covers are zero.
    fn pieces(&mut self, pos: u64, len: usize, at: usize, out: &mut Vec<Piece>) -> Result<()> {
        let mut buf = vec![0u8; len];
        self.seek(SeekFrom::Start(pos))
            .and_then(|_| self.read_exact(&mut buf))
            .map_err(|e| Error::Invalid(e.to_string()))?;
        out.push(Piece { at, from: PieceSrc::Plain(Arc::new(buf)), skip: 0, n: len });
        Ok(())
    }
}

/// Decoded blocks kept for pieces: a shrunk volume's moved data comes from
/// all over, often a few clusters at a time from the same blocks.
const CACHED: usize = 64;

/// Hand blocks `which` (in that order) of `src` to `sink`, in order, read
/// and decoded on workers, a few blocks ahead. This thread only says
/// where each block is and hands it on, so the sink (disk writes) never
/// waits for a read.
pub fn run(
    src: &mut dyn BlockSource,
    which: impl IntoIterator<Item = usize>,
    sink: &mut dyn FnMut(usize, Vec<u8>) -> Result<()>,
) -> Result<()> {
    // Workers mostly wait on reads, so a few cores still get as many.
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(8, 16);
    let ahead = (threads * 2) as u64;
    let cache = Cache::new(CACHED);
    let mut which = which.into_iter();
    let (job_tx, job_rx) = mpsc::channel::<(u64, Fetched)>();
    let job_rx = Mutex::new(job_rx);
    let (done_tx, done_rx) = mpsc::channel::<(u64, Result<Vec<u8>>)>();
    std::thread::scope(|s| {
        for _ in 0..threads {
            let (rx, tx, cache) = (&job_rx, done_tx.clone(), &cache);
            s.spawn(move || {
                loop {
                    let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((seq, f)) = job else { break };
                    if tx.send((seq, f.assemble(Some(cache)))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(done_tx);
        let mut job_tx = Some(job_tx);
        let r = (|| -> Result<()> {
            let mut order: VecDeque<usize> = VecDeque::new();
            let mut ready: BTreeMap<u64, Result<Vec<u8>>> = BTreeMap::new();
            let (mut sent, mut next, mut more) = (0u64, 0u64, true);
            loop {
                while more && sent - next < ahead {
                    match which.next() {
                        Some(i) => {
                            let f = src.fetch(i)?;
                            order.push_back(i);
                            let tx = job_tx.as_ref().expect("open until the end");
                            tx.send((sent, f)).map_err(|_| Error::Invalid("the decoding threads stopped".into()))?;
                            sent += 1;
                        }
                        None => more = false,
                    }
                }
                if next == sent {
                    return Ok(());
                }
                let (seq, d) = done_rx
                    .recv()
                    .map_err(|_| Error::Invalid("the decoding threads stopped".into()))?;
                ready.insert(seq, d);
                while let Some(d) = ready.remove(&next) {
                    let i = order.pop_front().expect("one index per block sent");
                    next += 1;
                    sink(i, d?)?;
                }
            }
        })();
        // Workers stop once no more jobs can come.
        drop(job_tx.take());
        r
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Compression;

    struct Src(Vec<Vec<u8>>);

    impl BlockSource for Src {
        fn total_bytes(&self) -> u64 {
            self.0.iter().map(|b| b.len() as u64).sum()
        }
        fn block_size(&self) -> u32 {
            4096
        }
        fn len(&self) -> usize {
            self.0.len()
        }
        fn block(&self, i: usize) -> (u64, u32) {
            (i as u64 * 4096, self.0[i].len() as u32)
        }
        fn read(&mut self, i: usize) -> Result<Vec<u8>> {
            self.fetch(i)?.assemble(None)
        }
        fn fetch(&mut self, i: usize) -> Result<Fetched> {
            let raw = &self.0[i];
            Ok(Fetched::stored(Stored {
                key: i as u64,
                obj: Obj::Bytes(object::encode(raw, Compression::Fast)),
                length: raw.len() as u32,
                hash: *blake3::hash(raw).as_bytes(),
                what: format!("block {i}"),
            }))
        }
    }

    #[test]
    fn hands_blocks_on_in_order() {
        let blocks: Vec<Vec<u8>> = (0..200u32).map(|i| vec![(i % 251) as u8; 4096]).collect();
        let mut src = Src(blocks.clone());
        let mut got = Vec::new();
        run(&mut src, (0..200).filter(|i| i % 3 != 0), &mut |i, d| {
            got.push((i, d));
            Ok(())
        })
        .unwrap();
        let want: Vec<usize> = (0..200).filter(|i| i % 3 != 0).collect();
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), want);
        for (i, d) in got {
            assert_eq!(d, blocks[i]);
        }
    }

    #[test]
    fn a_damaged_block_stops_it() {
        let mut src = Src((0..50u8).map(|i| vec![i; 4096]).collect());
        let mut n = 0;
        let e = run(&mut src, 0..50, &mut |i, _| {
            n += 1;
            if i == 20 { Err(Error::Invalid("stop".into())) } else { Ok(()) }
        })
        .unwrap_err();
        assert_eq!(e.to_string(), "stop");
        assert_eq!(n, 21);
    }

    #[test]
    fn puts_pieces_together() {
        let raw: Vec<u8> = (0..8192u32).map(|i| (i % 253) as u8).collect();
        let s = Arc::new(Stored {
            key: 7,
            obj: Obj::Bytes(object::encode(&raw, Compression::Fast)),
            length: raw.len() as u32,
            hash: *blake3::hash(&raw).as_bytes(),
            what: "b".into(),
        });
        let f = Fetched {
            len: 100,
            pieces: vec![
                Piece { at: 0, from: PieceSrc::Stored(s.clone()), skip: 10, n: 20 },
                Piece { at: 50, from: PieceSrc::Stored(s), skip: 5000, n: 30 },
                Piece { at: 60, from: PieceSrc::Plain(Arc::new(vec![9; 5])), skip: 0, n: 5 },
            ],
        };
        let cache = Cache::new(2);
        let d = f.assemble(Some(&cache)).unwrap();
        assert_eq!(&d[..20], &raw[10..30]);
        assert!(d[20..50].iter().all(|&b| b == 0));
        assert_eq!(&d[50..60], &raw[5000..5010]);
        assert_eq!(&d[60..65], &[9; 5]);
        assert_eq!(&d[65..80], &raw[5015..5030]);
    }

    #[test]
    fn puts_together_a_block_from_more_stored_blocks_than_it_keeps() {
        let raws: Vec<Vec<u8>> = (0..(LOCAL as u8 * 3)).map(|i| vec![i + 1; 4096]).collect();
        let stored: Vec<Arc<Stored>> = raws
            .iter()
            .enumerate()
            .map(|(i, raw)| {
                Arc::new(Stored {
                    key: i as u64,
                    obj: Obj::Bytes(object::encode(raw, Compression::Fast)),
                    length: raw.len() as u32,
                    hash: *blake3::hash(raw).as_bytes(),
                    what: format!("b{i}"),
                })
            })
            .collect();
        // Every stored block once, then the first again, long after it
        // left the worker's own few.
        let order: Vec<usize> = (0..stored.len()).chain([0]).collect();
        for cache in [None, Some(Cache::new(2))] {
            let pieces = order
                .iter()
                .enumerate()
                .map(|(k, &i)| Piece { at: k * 8, from: PieceSrc::Stored(stored[i].clone()), skip: 0, n: 8 })
                .collect();
            let d = Fetched { len: order.len() * 8, pieces }.assemble(cache.as_ref()).unwrap();
            for (k, &i) in order.iter().enumerate() {
                assert!(d[k * 8..k * 8 + 8].iter().all(|&b| b == i as u8 + 1), "piece {k}");
            }
        }
    }
}

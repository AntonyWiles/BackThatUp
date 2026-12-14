//! Repository on disk: config, chunk store, snapshot store.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, IoCtx, Result};
use crate::object::{self, Compression};
use crate::snapshot::{ChunkId, Snapshot};

/// Format 2 stores new chunks in pack files; format 1 repositories (one file
/// per chunk) are still read, and become format 2 when chunks are next added.
const FORMAT: u32 = 2;
const OLDEST_FORMAT: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ChunkerParams {
    pub min: u32,
    pub avg: u32,
    pub max: u32,
}

impl Default for ChunkerParams {
    fn default() -> Self {
        // ~1 MiB average: small enough that an edit in a large file stores
        // little, large enough that a big repository isn't millions of files.
        ChunkerParams {
            min: 256 * 1024,
            avg: 1024 * 1024,
            max: 4 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub format: u32,
    pub id: String,
    pub created: u64,
    pub compression: Compression,
    pub chunker: ChunkerParams,
}

pub struct Repo {
    root: PathBuf,
    pub config: Config,
    /// Where each stored chunk is. Loaded on first use.
    index: Mutex<Option<Index>>,
    /// Chunks queued to be written and not yet flushed.
    queued: HashSet<ChunkId>,
    /// The pack last read from, kept open for the next read.
    reader: Mutex<Option<(u32, File)>>,
    /// Background threads compressing and writing queued chunks.
    writer: Option<Writer>,
}

/// Where a stored chunk is.
#[derive(Debug, Clone, Copy)]
enum Loc {
    /// Its own file in `chunks\` (repositories written before packs).
    Loose,
    Packed { pack: u32, offset: u64, len: u32 },
}

#[derive(Default)]
struct Index {
    /// Pack names; `Loc::Packed::pack` is a position in this list.
    packs: Vec<String>,
    chunks: HashMap<ChunkId, Loc>,
}

impl Index {
    fn add_pack(&mut self, name: String, entries: &[crate::pack::Entry]) {
        let k = self.packs.len() as u32;
        self.packs.push(name);
        for e in entries {
            // A chunk in two packs (a clean-up stopped half way): either does.
            self.chunks
                .entry(e.id)
                .or_insert(Loc::Packed { pack: k, offset: e.offset, len: e.len });
        }
    }
}

/// A chunk waiting to be compressed and written.
struct Job {
    id: ChunkId,
    data: Vec<u8>,
    compression: Compression,
}

/// What the writer threads report back.
#[derive(Default)]
struct WriterState {
    /// Bytes written to disk so far.
    written: AtomicU64,
    failed: AtomicBool,
    /// The first error; later chunks are dropped once one is set.
    error: Mutex<Option<Error>>,
    /// The pack the compressed chunks are appended to.
    packs: Mutex<Option<crate::pack::PackWriter>>,
}

/// A pool of threads that compress chunks while the caller keeps reading and
/// hashing, and append them to pack files.
struct Writer {
    tx: SyncSender<Job>,
    threads: Vec<JoinHandle<()>>,
    state: Arc<WriterState>,
}

impl Writer {
    fn start(packs: &Path) -> Writer {
        // Leave one core for the thread that reads, chunks and hashes.
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .saturating_sub(1)
            .clamp(1, 16);
        // A couple of chunks waiting per thread keeps them busy; the bound
        // caps memory at a few dozen chunks (each at most 4 MiB).
        let (tx, rx) = sync_channel::<Job>(n * 2);
        let rx = Arc::new(Mutex::new(rx));
        let state = Arc::new(WriterState {
            packs: Mutex::new(Some(crate::pack::PackWriter::new(packs))),
            ..Default::default()
        });
        let threads = (0..n)
            .map(|_| {
                let rx = Arc::clone(&rx);
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    loop {
                        // The lock is held only while waiting for the next job.
                        let job = rx.lock().expect("writer queue").recv();
                        let Ok(job) = job else { break };
                        if state.failed.load(Ordering::Relaxed) {
                            continue;
                        }
                        match write_chunk(&job, &state) {
                            Ok(n) => {
                                state.written.fetch_add(n, Ordering::Relaxed);
                            }
                            Err(e) => {
                                let mut first = state.error.lock().expect("writer error");
                                if first.is_none() {
                                    *first = Some(e);
                                }
                                state.failed.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                })
            })
            .collect();
        Writer { tx, threads, state }
    }

    /// Wait for every queued chunk and close the last pack. Returns the
    /// bytes written and the packs closed, or the first error.
    fn finish(self) -> Result<(u64, Vec<(String, Vec<crate::pack::Entry>)>)> {
        drop(self.tx);
        for t in self.threads {
            if t.join().is_err() {
                return Err(Error::Invalid("a chunk writer thread crashed".into()));
            }
        }
        if let Some(e) = self.state.error.lock().expect("writer error").take() {
            return Err(e);
        }
        let mut w = self.state.packs.lock().expect("pack writer").take().expect("pack writer");
        w.close()?;
        let closed = std::mem::take(&mut w.closed);
        Ok((self.state.written.load(Ordering::Relaxed), closed))
    }
}

fn write_chunk(job: &Job, state: &WriterState) -> Result<u64> {
    let obj = object::encode(&job.data, job.compression);
    let mut packs = state.packs.lock().expect("pack writer");
    packs.as_mut().expect("pack writer").add(job.id, &obj)?;
    Ok(obj.len() as u64)
}

/// Write via a temporary file and rename, so a crash never leaves a
/// half-written object under its final name.
/// The data is flushed to the device before the rename, so after a power cut
/// a file under its real name is either complete or absent.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp).ctx(&tmp)?;
        f.write_all(data).ctx(&tmp)?;
        f.sync_all().ctx(&tmp)?;
    }
    fs::rename(&tmp, path).ctx(path)
}

/// Exclusive hold on a repository, for operations that add or remove data
/// (backup, forget, prune, repair). Released when dropped, and by Windows
/// if the process dies, so a crash never leaves a stale lock behind.
pub struct Lock {
    _file: File,
}

const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;

pub(crate) fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Drop for Repo {
    /// Wait for chunks still being written, so no writer outlives the repo.
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl Repo {
    /// Create a new, empty repository. `path` must not exist or be empty.
    pub fn init(path: &Path, compression: Compression) -> Result<Repo> {
        if path.exists() {
            let mut rd = fs::read_dir(path).ctx(path)?;
            if rd.next().is_some() {
                return Err(Error::Invalid(format!(
                    "{} is not empty; a repository needs an empty folder",
                    path.display()
                )));
            }
        }
        fs::create_dir_all(path.join("chunks")).ctx(path)?;
        fs::create_dir_all(path.join("snapshots")).ctx(path)?;

        let created = now_secs();
        let seed = format!("{}|{}|{created}", path.display(), std::process::id());
        let config = Config {
            format: FORMAT,
            id: blake3::hash(seed.as_bytes()).to_hex()[..16].to_string(),
            created,
            compression,
            chunker: ChunkerParams::default(),
        };
        let json = serde_json::to_vec_pretty(&config).expect("config serializes");
        write_atomic(&path.join("config"), &json)?;

        Ok(Repo {
            root: path.to_path_buf(),
            config,
            index: Mutex::new(Some(Index::default())),
            queued: HashSet::new(),
            reader: Mutex::new(None),
            writer: None,
        })
    }

    pub fn open(path: &Path) -> Result<Repo> {
        let cfg_path = path.join("config");
        let raw = fs::read(&cfg_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::Invalid(format!("{} is not a BTU repository", path.display()))
            } else {
                Error::io(&cfg_path, e)
            }
        })?;
        let config: Config =
            serde_json::from_slice(&raw).map_err(|e| Error::Corrupt(format!("config: {e}")))?;
        if !(OLDEST_FORMAT..=FORMAT).contains(&config.format) {
            return Err(Error::Invalid(format!(
                "repository format {} is not supported by this version",
                config.format
            )));
        }
        Ok(Repo {
            root: path.to_path_buf(),
            config,
            index: Mutex::new(None),
            queued: HashSet::new(),
            reader: Mutex::new(None),
            writer: None,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Take the repository lock. Fails at once, saying who holds it, if
    /// another backup, forget or prune is running.
    pub fn lock(&self, purpose: &str) -> Result<Lock> {
        let path = self.root.join("lock");
        // Others may read the holder's details but not open it for writing.
        const FILE_SHARE_READ: u32 = 1;
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
        {
            Ok(mut f) => {
                let info = format!(
                    "{purpose} by process {} on {} since {}
",
                    std::process::id(),
                    std::env::var("COMPUTERNAME").unwrap_or_default(),
                    crate::time::format(now_secs())
                );
                f.set_len(0).ctx(&path)?;
                f.write_all(info.as_bytes()).ctx(&path)?;
                f.flush().ctx(&path)?;
                Ok(Lock { _file: f })
            }
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
                ) =>
            {
                let mut holder = String::new();
                if let Ok(mut f) = File::open(&path) {
                    let _ = f.read_to_string(&mut holder);
                }
                let holder = holder.trim();
                Err(Error::Invalid(format!(
                    "the repository is busy: {}",
                    if holder.is_empty() {
                        "another operation is running"
                    } else {
                        holder
                    }
                )))
            }
            Err(e) => Err(Error::io(&path, e)),
        }
    }

    /// Remove temporary files left by an interrupted run. Call with the lock
    /// held. Returns how many were removed.
    pub fn remove_stray_temp_files(&mut self) -> Result<usize> {
        let mut n = 0;
        let mut dirs = vec![self.root.join("snapshots"), self.root.clone()];
        if self.images_dir().is_dir() {
            dirs.push(self.images_dir());
        }
        let chunks = self.root.join("chunks");
        for sub in fs::read_dir(&chunks).ctx(&chunks)? {
            let sub = sub.ctx(&chunks)?.path();
            if sub.is_dir() {
                dirs.push(sub);
            }
        }
        let packs = self.packs_dir();
        if packs.is_dir() {
            dirs.push(packs.clone());
        }
        for d in dirs {
            for f in fs::read_dir(&d).ctx(&d)? {
                let p = f.ctx(&d)?.path();
                let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                // A pack without an index: written but never finished.
                let unfinished = d == packs && ext == "pack" && !p.with_extension("idx").exists();
                if (ext == "tmp" || unfinished) && p.is_file() {
                    fs::remove_file(&p).ctx(&p)?;
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    /// Append a line to this month's log in `logs/`. Logging must never stop
    /// a backup, so failures are ignored.
    pub fn log(&self, msg: &str) {
        let now = now_secs();
        let stamp = crate::time::format(now);
        let dir = self.root.join("logs");
        let _ = fs::create_dir_all(&dir);
        let file = dir.join(format!("{}.log", &stamp[..7]));
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(file) {
            let mut text = String::new();
            for line in msg.lines() {
                text.push_str(&format!(
                    "{stamp}  {line}
"
                ));
            }
            let _ = f.write_all(text.as_bytes());
        }
    }

    /// Delete a snapshot file (its chunks stay until a prune).
    pub fn delete_snapshot(&self, id: &str) -> Result<()> {
        if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::Invalid(format!("'{id}' is not a snapshot id")));
        }
        let p = self.root.join("snapshots").join(id);
        fs::remove_file(&p).ctx(&p)
    }

    /// Delete a stored chunk. Returns the bytes freed on disk.
    pub fn delete_chunk(&mut self, id: &ChunkId) -> Result<u64> {
        self.delete_chunks(&HashSet::from([*id]))
    }

    /// Delete stored chunks. A pack holding some of them is rewritten
    /// without them (the others are copied as they are), and removed when
    /// it holds nothing else. Returns the bytes freed on disk.
    pub fn delete_chunks(&mut self, ids: &HashSet<ChunkId>) -> Result<u64> {
        self.flush()?;
        // No pack may be held open while it is removed.
        *self.reader.get_mut().expect("pack reader") = None;
        self.load_index()?;
        let dir = self.packs_dir();
        let index = self.index.get_mut().expect("index").as_mut().expect("loaded");
        let mut freed = 0u64;
        let mut packs: Vec<u32> = Vec::new();
        for id in ids {
            match index.chunks.get(id) {
                Some(Loc::Loose) => {
                    let p = self.root.join("chunks").join(&id.to_hex()[..2]).join(id.to_hex());
                    freed += fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    match fs::remove_file(&p) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(Error::io(&p, e)),
                    }
                    index.chunks.remove(id);
                }
                Some(Loc::Packed { pack, .. }) => packs.push(*pack),
                None => {}
            }
        }
        packs.sort_unstable();
        packs.dedup();
        for k in packs {
            let name = index.packs[k as usize].clone();
            let old = crate::pack::pack_path(&dir, &name);
            let old_idx = crate::pack::idx_path(&dir, &name);
            let entries = crate::pack::read_index(&old_idx)?;
            let keep: Vec<_> = entries.iter().filter(|e| !ids.contains(&e.id)).collect();
            let old_size = fs::metadata(&old).map(|m| m.len()).unwrap_or(0);
            let mut new_size = 0u64;
            if !keep.is_empty() {
                // The kept chunks go to a new pack first, so they are never
                // missing even if this stops half way.
                let mut src = File::open(&old).ctx(&old)?;
                let mut w = crate::pack::PackWriter::with_target(&dir, u64::MAX);
                for e in &keep {
                    let obj = crate::pack::read_at(&mut src, &old, e.offset, e.len)?;
                    w.add(e.id, &obj)?;
                    new_size += u64::from(e.len);
                }
                w.close()?;
                for (n, es) in std::mem::take(&mut w.closed) {
                    let at = index.packs.len() as u32;
                    index.packs.push(n);
                    for e in es {
                        index
                            .chunks
                            .insert(e.id, Loc::Packed { pack: at, offset: e.offset, len: e.len });
                    }
                }
            }
            fs::remove_file(&old_idx).ctx(&old_idx)?;
            fs::remove_file(&old).ctx(&old)?;
            for e in &entries {
                if ids.contains(&e.id) {
                    index.chunks.remove(&e.id);
                }
            }
            freed += old_size.saturating_sub(new_size);
        }
        Ok(freed)
    }

    /// Folder holding single-file partition image containers.
    pub fn images_dir(&self) -> PathBuf {
        self.root.join("images")
    }

    /// Path of image container `name`. Refuses names that aren't plain file
    /// names, so a damaged snapshot can't point outside the repository.
    pub fn image_path(&self, name: &str) -> Result<PathBuf> {
        let plain = !name.is_empty()
            && !name.contains(['/', '\\', ':'])
            && name != "."
            && name != ".."
            && name.ends_with(&format!(".{}", crate::container::EXTENSION));
        if !plain {
            return Err(Error::Corrupt(format!("'{name}' is not an image file name")));
        }
        Ok(self.images_dir().join(name))
    }

    /// Names of the image containers on disk.
    pub fn image_names(&self) -> Result<Vec<String>> {
        let dir = self.images_dir();
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for f in fs::read_dir(&dir).ctx(&dir)? {
            let f = f.ctx(&dir)?;
            if let Some(n) = f.file_name().to_str()
                && n.ends_with(&format!(".{}", crate::container::EXTENSION))
            {
                out.push(n.to_owned());
            }
        }
        out.sort();
        Ok(out)
    }

    pub fn set_compression(&mut self, c: Compression) {
        self.config.compression = c;
    }

    fn chunk_path(&self, id: &ChunkId) -> PathBuf {
        let hex = id.to_hex();
        self.root.join("chunks").join(&hex[..2]).join(hex)
    }

    fn packs_dir(&self) -> PathBuf {
        self.root.join("packs")
    }

    /// Read where every stored chunk is, if not done yet.
    fn load_index(&self) -> Result<()> {
        let mut guard = self.index.lock().expect("index");
        if guard.is_some() {
            return Ok(());
        }
        let mut index = Index::default();
        let dir = self.root.join("chunks");
        if dir.is_dir() {
            for sub in fs::read_dir(&dir).ctx(&dir)? {
                let sub = sub.ctx(&dir)?.path();
                if !sub.is_dir() {
                    continue;
                }
                for f in fs::read_dir(&sub).ctx(&sub)? {
                    let f = f.ctx(&sub)?;
                    if let Some(id) = f.file_name().to_str().and_then(ChunkId::from_hex) {
                        index.chunks.insert(id, Loc::Loose);
                    }
                }
            }
        }
        let packs = self.packs_dir();
        if packs.is_dir() {
            let mut names = Vec::new();
            for f in fs::read_dir(&packs).ctx(&packs)? {
                let p = f.ctx(&packs)?.path();
                if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("idx"))
                    && let Some(n) = p.file_stem().and_then(|n| n.to_str())
                {
                    names.push(n.to_owned());
                }
            }
            names.sort();
            for n in names {
                match crate::pack::read_index(&crate::pack::idx_path(&packs, &n)) {
                    Ok(entries) => index.add_pack(n, &entries),
                    // Its chunks count as missing: a check reports them and
                    // the next backup stores them again.
                    Err(e) => self.log(&format!("skipped a damaged pack index: {e}")),
                }
            }
        }
        *guard = Some(index);
        Ok(())
    }

    fn locate(&self, id: &ChunkId) -> Result<Option<Loc>> {
        self.load_index()?;
        Ok(self.index.lock().expect("index").as_ref().expect("loaded").chunks.get(id).copied())
    }

    /// All chunk ids currently stored or queued.
    pub fn chunk_ids(&mut self) -> Result<HashSet<ChunkId>> {
        self.load_index()?;
        let index = self.index.get_mut().expect("index").as_ref().expect("loaded");
        let mut set: HashSet<ChunkId> = index.chunks.keys().copied().collect();
        set.extend(self.queued.iter().copied());
        Ok(set)
    }

    pub fn has_chunk(&mut self, id: &ChunkId) -> Result<bool> {
        if self.queued.contains(id) {
            return Ok(true);
        }
        Ok(self.locate(id)?.is_some())
    }

    /// Store a chunk now if it isn't already present. Returns the number of
    /// bytes written to disk (0 when deduplicated).
    pub fn put_chunk(&mut self, id: ChunkId, data: &[u8]) -> Result<u64> {
        if !self.queue_chunk(id, data.to_vec())? {
            return Ok(0);
        }
        self.flush()
    }

    /// Queue a chunk to be compressed and written in the background, if it
    /// isn't already stored or queued. Returns whether it was queued.
    ///
    /// Call [`Repo::flush`] before saving a snapshot that uses the chunk: until
    /// then it may not be on disk. A write error comes back from a later call
    /// to this or from `flush`.
    pub fn queue_chunk(&mut self, id: ChunkId, data: Vec<u8>) -> Result<bool> {
        if self
            .writer
            .as_ref()
            .is_some_and(|w| w.state.failed.load(Ordering::Relaxed))
        {
            self.flush()?;
        }
        if self.has_chunk(&id)? {
            return Ok(false);
        }
        if self.writer.is_none() {
            if self.config.format < FORMAT {
                // Older versions can't read packs: make them refuse this
                // repository rather than report its new chunks missing.
                self.config.format = FORMAT;
                let json = serde_json::to_vec_pretty(&self.config).expect("config serializes");
                write_atomic(&self.root.join("config"), &json)?;
            }
            self.writer = Some(Writer::start(&self.packs_dir()));
        }
        let job = Job {
            id,
            data,
            compression: self.config.compression,
        };
        let writer = self.writer.as_ref().expect("started");
        if writer.tx.send(job).is_err() {
            // Only if every writer thread has died; flush says why.
            self.flush()?;
            return Err(Error::Invalid("the chunk writers stopped".into()));
        }
        self.queued.insert(id);
        Ok(true)
    }

    /// Bytes the background writers have written since the last flush.
    pub fn written_in_background(&self) -> u64 {
        self.writer
            .as_ref()
            .map_or(0, |w| w.state.written.load(Ordering::Relaxed))
    }

    /// Wait until every queued chunk is on disk. Returns the bytes they took.
    /// After an error, which chunks made it is unknown, so where chunks are
    /// is read from disk again on next use.
    pub fn flush(&mut self) -> Result<u64> {
        let Some(w) = self.writer.take() else {
            return Ok(0);
        };
        self.queued.clear();
        match w.finish() {
            Ok((n, closed)) => {
                if let Some(index) = self.index.get_mut().expect("index").as_mut() {
                    for (name, entries) in closed {
                        index.add_pack(name, &entries);
                    }
                }
                Ok(n)
            }
            Err(e) => {
                *self.index.get_mut().expect("index") = None;
                Err(e)
            }
        }
    }

    /// A chunk's stored bytes (still compressed), as on disk.
    fn read_raw(&self, id: &ChunkId) -> Result<Vec<u8>> {
        match self.locate(id)? {
            Some(Loc::Packed { pack, offset, len }) => {
                let path = {
                    let index = self.index.lock().expect("index");
                    crate::pack::pack_path(
                        &self.packs_dir(),
                        &index.as_ref().expect("loaded").packs[pack as usize],
                    )
                };
                let mut reader = self.reader.lock().expect("pack reader");
                if reader.as_ref().is_none_or(|(k, _)| *k != pack) {
                    *reader = Some((pack, File::open(&path).ctx(&path)?));
                }
                let (_, f) = reader.as_mut().expect("opened");
                crate::pack::read_at(f, &path, offset, len)
            }
            // Loose, or missing: reading the file says which.
            _ => {
                let path = self.chunk_path(id);
                fs::read(&path).ctx(&path)
            }
        }
    }

    /// Decode a chunk's stored bytes and check they hash to its id.
    fn decode_chunk(id: &ChunkId, obj: &[u8]) -> Result<Vec<u8>> {
        let data = object::decode(obj).map_err(|e| Error::Corrupt(format!("chunk {id}: {e}")))?;
        if ChunkId::of(&data) != *id {
            return Err(Error::Corrupt(format!(
                "chunk {id}: content does not match its hash"
            )));
        }
        Ok(data)
    }

    /// Read a chunk and check it hashes to its id.
    pub fn get_chunk(&self, id: &ChunkId) -> Result<Vec<u8>> {
        Self::decode_chunk(id, &self.read_raw(id)?)
    }

    /// Read many chunks, checking each hashes to its id, in the order they
    /// sit on disk (so a pack is read straight through) and with the next
    /// ones read while the current one is decoded. `each` gets every chunk
    /// with its data or what went wrong, and its count so far.
    pub fn read_chunks(
        &self,
        ids: &[ChunkId],
        each: &mut dyn FnMut(usize, &ChunkId, Result<Vec<u8>>),
    ) -> Result<()> {
        let mut ids = ids.to_vec();
        self.sort_by_location(&mut ids)?;
        std::thread::scope(|s| {
            let (tx, rx) = sync_channel::<(ChunkId, Result<Vec<u8>>)>(16);
            let ids = &ids;
            s.spawn(move || {
                for id in ids {
                    if tx.send((*id, self.read_raw(id))).is_err() {
                        break;
                    }
                }
            });
            for (i, (id, raw)) in rx.into_iter().enumerate() {
                each(i + 1, &id, raw.and_then(|obj| Self::decode_chunk(&id, &obj)));
            }
        });
        Ok(())
    }

    /// Put `ids` in the order they are stored: pack by pack, front to back.
    pub fn sort_by_location(&self, ids: &mut [ChunkId]) -> Result<()> {
        self.load_index()?;
        let index = self.index.lock().expect("index");
        let index = index.as_ref().expect("loaded");
        ids.sort_by_cached_key(|id| match index.chunks.get(id) {
            Some(Loc::Packed { pack, offset, .. }) => (0u8, *pack, *offset, *id),
            _ => (1, 0, 0, *id),
        });
        Ok(())
    }

    /// Size on disk of a stored chunk.
    pub fn chunk_disk_size(&self, id: &ChunkId) -> Option<u64> {
        match self.locate(id).ok()?? {
            Loc::Packed { len, .. } => Some(u64::from(len)),
            Loc::Loose => fs::metadata(self.chunk_path(id)).ok().map(|m| m.len()),
        }
    }

    /// The file a stored chunk is in, and its offset and length there (for
    /// tests that damage one on purpose).
    #[doc(hidden)]
    pub fn chunk_location(&self, id: &ChunkId) -> Option<(PathBuf, u64, u64)> {
        match self.locate(id).ok()?? {
            Loc::Packed { pack, offset, len } => {
                let index = self.index.lock().expect("index");
                let name = &index.as_ref()?.packs[pack as usize];
                Some((crate::pack::pack_path(&self.packs_dir(), name), offset, u64::from(len)))
            }
            Loc::Loose => {
                let p = self.chunk_path(id);
                let len = fs::metadata(&p).ok()?.len();
                Some((p, 0, len))
            }
        }
    }

    /// Save a snapshot. Returns its id (hex). Every chunk it uses must be on
    /// disk first, so this refuses while queued chunks haven't been flushed.
    pub fn save_snapshot(&self, snap: &Snapshot) -> Result<String> {
        if self.writer.is_some() {
            return Err(Error::Invalid(
                "chunks are still being written; flush before saving a snapshot".into(),
            ));
        }
        let json = serde_json::to_vec(snap).expect("snapshot serializes");
        // Snapshot lists compress very well, so always compress them.
        let level = match self.config.compression {
            Compression::None => Compression::Fast,
            c => c,
        };
        let obj = object::encode(&json, level);
        let id = blake3::hash(&obj).to_hex().to_string();
        write_atomic(&self.root.join("snapshots").join(&id), &obj)?;
        Ok(id)
    }

    pub fn load_snapshot(&self, id: &str) -> Result<Snapshot> {
        let path = self.root.join("snapshots").join(id);
        let obj = fs::read(&path).ctx(&path)?;
        if blake3::hash(&obj).to_hex().as_str() != id {
            return Err(Error::Corrupt(format!(
                "snapshot {id}: content does not match its hash"
            )));
        }
        let json =
            object::decode(&obj).map_err(|e| Error::Corrupt(format!("snapshot {id}: {e}")))?;
        serde_json::from_slice(&json).map_err(|e| Error::Corrupt(format!("snapshot {id}: {e}")))
    }

    /// All snapshot ids, oldest first.
    pub fn snapshots(&self) -> Result<Vec<(String, Snapshot)>> {
        let dir = self.root.join("snapshots");
        let mut out = Vec::new();
        for f in fs::read_dir(&dir).ctx(&dir)? {
            let f = f.ctx(&dir)?;
            let Some(name) = f.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.len() != 64 || !name.bytes().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let snap = self.load_snapshot(&name)?;
            out.push((name, snap));
        }
        out.sort_by(|a, b| a.1.order().cmp(&b.1.order()).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }

    /// Find a snapshot by id prefix, or `latest`.
    pub fn find_snapshot(&self, query: &str) -> Result<(String, Snapshot)> {
        let mut all = self.snapshots()?;
        if query == "latest" {
            return all
                .pop()
                .ok_or_else(|| Error::Invalid("the repository has no snapshots".into()));
        }
        let q = query.to_ascii_lowercase();
        let mut hits: Vec<_> = all
            .into_iter()
            .filter(|(id, _)| id.starts_with(&q))
            .collect();
        match hits.len() {
            0 => Err(Error::Invalid(format!("no snapshot matches '{query}'"))),
            1 => Ok(hits.pop().expect("one hit")),
            n => Err(Error::Invalid(format!(
                "'{query}' matches {n} snapshots; use more characters"
            ))),
        }
    }
}

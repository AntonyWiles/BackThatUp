//! Repository on disk: config, chunk store, snapshot store.

use std::collections::HashSet;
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

const FORMAT: u32 = 1;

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
    /// Chunk ids present on disk, or queued to be written. Loaded on first use.
    known: Option<HashSet<ChunkId>>,
    /// Background threads compressing and writing queued chunks.
    writer: Option<Writer>,
}

/// A chunk waiting to be compressed and written.
struct Job {
    data: Vec<u8>,
    path: PathBuf,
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
}

/// A pool of threads that compress and write chunks while the caller keeps
/// reading and hashing. Compression (zstd at the higher levels especially)
/// and the flush-to-disk per chunk are the slow parts of a backup.
struct Writer {
    tx: SyncSender<Job>,
    threads: Vec<JoinHandle<()>>,
    state: Arc<WriterState>,
}

impl Writer {
    fn start() -> Writer {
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
        let state = Arc::new(WriterState::default());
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
                        match write_chunk(&job) {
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

    /// Wait for every queued chunk. Returns the bytes written, or the first
    /// error.
    fn finish(self) -> Result<u64> {
        drop(self.tx);
        for t in self.threads {
            if t.join().is_err() {
                return Err(Error::Invalid("a chunk writer thread crashed".into()));
            }
        }
        match self.state.error.lock().expect("writer error").take() {
            Some(e) => Err(e),
            None => Ok(self.state.written.load(Ordering::Relaxed)),
        }
    }
}

fn write_chunk(job: &Job) -> Result<u64> {
    let obj = object::encode(&job.data, job.compression);
    let parent = job.path.parent().expect("chunk path has a parent");
    fs::create_dir_all(parent).ctx(parent)?;
    write_atomic(&job.path, &obj)?;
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
            known: Some(HashSet::new()),
            writer: None,
        })
    }

    pub fn open(path: &Path) -> Result<Repo> {
        let cfg_path = path.join("config");
        let raw = fs::read(&cfg_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::Invalid(format!("{} is not a BackThatUp repository", path.display()))
            } else {
                Error::io(&cfg_path, e)
            }
        })?;
        let config: Config =
            serde_json::from_slice(&raw).map_err(|e| Error::Corrupt(format!("config: {e}")))?;
        if config.format != FORMAT {
            return Err(Error::Invalid(format!(
                "repository format {} is not supported by this version",
                config.format
            )));
        }
        Ok(Repo {
            root: path.to_path_buf(),
            config,
            known: None,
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
        for d in dirs {
            for f in fs::read_dir(&d).ctx(&d)? {
                let p = f.ctx(&d)?.path();
                if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("tmp")) && p.is_file() {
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

    /// Delete a stored chunk. Returns its size on disk.
    pub fn delete_chunk(&mut self, id: &ChunkId) -> Result<u64> {
        let p = self.chunk_path(id);
        let size = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        match fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&p, e)),
        }
        if let Some(k) = self.known.as_mut() {
            k.remove(id);
        }
        Ok(size)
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

    /// All chunk ids currently stored.
    pub fn chunk_ids(&mut self) -> Result<&HashSet<ChunkId>> {
        if self.known.is_none() {
            let mut set = HashSet::new();
            let dir = self.root.join("chunks");
            for sub in fs::read_dir(&dir).ctx(&dir)? {
                let sub = sub.ctx(&dir)?.path();
                if !sub.is_dir() {
                    continue;
                }
                for f in fs::read_dir(&sub).ctx(&sub)? {
                    let f = f.ctx(&sub)?;
                    if let Some(id) = f.file_name().to_str().and_then(ChunkId::from_hex) {
                        set.insert(id);
                    }
                }
            }
            self.known = Some(set);
        }
        Ok(self.known.as_ref().expect("just loaded"))
    }

    pub fn has_chunk(&mut self, id: &ChunkId) -> Result<bool> {
        Ok(self.chunk_ids()?.contains(id))
    }

    /// Store a chunk if it isn't already present. Returns the number of bytes
    /// written to disk (0 when deduplicated).
    pub fn put_chunk(&mut self, id: ChunkId, data: &[u8]) -> Result<u64> {
        if self.has_chunk(&id)? {
            return Ok(0);
        }
        let obj = object::encode(data, self.config.compression);
        let path = self.chunk_path(&id);
        let parent = path.parent().expect("chunk path has a parent");
        fs::create_dir_all(parent).ctx(parent)?;
        write_atomic(&path, &obj)?;
        self.known.as_mut().expect("loaded by has_chunk").insert(id);
        Ok(obj.len() as u64)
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
        let job = Job {
            data,
            path: self.chunk_path(&id),
            compression: self.config.compression,
        };
        let writer = self.writer.get_or_insert_with(Writer::start);
        if writer.tx.send(job).is_err() {
            // Only if every writer thread has died; flush says why.
            self.flush()?;
            return Err(Error::Invalid("the chunk writers stopped".into()));
        }
        self.known.as_mut().expect("loaded by has_chunk").insert(id);
        Ok(true)
    }

    /// Bytes the background writers have written since the last flush.
    pub fn written_in_background(&self) -> u64 {
        self.writer
            .as_ref()
            .map_or(0, |w| w.state.written.load(Ordering::Relaxed))
    }

    /// Wait until every queued chunk is on disk. Returns the bytes they took.
    /// After an error, which chunks made it is unknown, so the list of stored
    /// chunks is read from disk again on next use.
    pub fn flush(&mut self) -> Result<u64> {
        let Some(w) = self.writer.take() else {
            return Ok(0);
        };
        let r = w.finish();
        if r.is_err() {
            self.known = None;
        }
        r
    }

    /// Read a chunk and check it hashes to its id.
    pub fn get_chunk(&self, id: &ChunkId) -> Result<Vec<u8>> {
        let path = self.chunk_path(id);
        let obj = fs::read(&path).ctx(&path)?;
        let data = object::decode(&obj).map_err(|e| Error::Corrupt(format!("chunk {id}: {e}")))?;
        if ChunkId::of(&data) != *id {
            return Err(Error::Corrupt(format!(
                "chunk {id}: content does not match its hash"
            )));
        }
        Ok(data)
    }

    /// Size on disk of a stored chunk.
    pub fn chunk_disk_size(&self, id: &ChunkId) -> Option<u64> {
        fs::metadata(self.chunk_path(id)).ok().map(|m| m.len())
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

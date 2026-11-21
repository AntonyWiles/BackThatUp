//! Repository on disk: config, chunk store, snapshot store.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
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
    /// Chunk ids present on disk. Loaded on first use.
    known: Option<HashSet<ChunkId>>,
}

/// Write via a temporary file and rename, so a crash never leaves a
/// half-written object under its final name.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data).ctx(&tmp)?;
    fs::rename(&tmp, path).ctx(path)
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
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

    /// Save a snapshot. Returns its id (hex).
    pub fn save_snapshot(&self, snap: &Snapshot) -> Result<String> {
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
        out.sort_by(|a, b| a.1.time.cmp(&b.1.time).then_with(|| a.0.cmp(&b.0)));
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

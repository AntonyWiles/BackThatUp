//! Back up one folder into a repository as a new snapshot.

use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use fastcdc::v2020::StreamCDC;

use crate::error::{Error, Result};
use crate::repo::{Repo, now_secs};
use crate::snapshot::{ChunkId, Entry, Kind, Snapshot};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    /// Total size of all files in the snapshot.
    pub bytes: u64,
    /// Bytes actually read from disk (unchanged files are skipped).
    pub bytes_read: u64,
    /// Files whose size and modified time matched the previous snapshot,
    /// so their chunks were reused without reading them.
    pub unchanged_files: u64,
    pub new_chunks: u64,
    /// Bytes written to the repository (after dedup and compression).
    pub bytes_stored: u64,
    pub skipped_links: u64,
    pub errors: u64,
}

pub struct Progress<'a> {
    pub stats: &'a Stats,
    pub current: &'a Path,
}

/// Back up `source` into `repo`. Unchanged files (same size and modified
/// time as in the previous snapshot of the same source) are not re-read.
pub fn backup(
    repo: &mut Repo,
    source: &Path,
    progress: &mut dyn FnMut(&Progress),
) -> Result<(String, Snapshot, Stats)> {
    let source = std::path::absolute(source).map_err(|e| Error::io(source, e))?;
    let source_md = fs::metadata(&source).map_err(|e| Error::io(&source, e))?;
    if !source_md.is_dir() {
        return Err(Error::Invalid(format!(
            "{} is not a folder",
            source.display()
        )));
    }
    let source_str = source.to_string_lossy().into_owned();

    // Previous snapshot of the same folder, for skipping unchanged files.
    let parent = repo
        .snapshots()?
        .into_iter()
        .rev()
        .find(|(_, s)| s.source.eq_ignore_ascii_case(&source_str))
        .map(|(_, s)| s);
    let parent_files: HashMap<&str, &Entry> = parent
        .iter()
        .flat_map(|s| s.entries.iter())
        .filter(|e| e.kind == Kind::File)
        .map(|e| (e.path.as_str(), e))
        .collect();

    let mut snap = Snapshot {
        time: now_secs(),
        host: std::env::var("COMPUTERNAME").unwrap_or_default(),
        source: source_str,
        files: 0,
        dirs: 0,
        bytes: 0,
        errors: Vec::new(),
        entries: Vec::new(),
    };
    let mut stats = Stats::default();
    let params = repo.config.chunker;

    let mut stack: Vec<PathBuf> = vec![source.clone()];
    while let Some(dir) = stack.pop() {
        let mut children: Vec<(PathBuf, Metadata)> = Vec::new();
        match fs::read_dir(&dir) {
            Ok(rd) => {
                for ent in rd {
                    match ent.and_then(|e| e.metadata().map(|m| (e.path(), m))) {
                        Ok(pm) => children.push(pm),
                        Err(e) => {
                            stats.errors += 1;
                            snap.errors.push(format!("{}: {e}", dir.display()));
                        }
                    }
                }
            }
            Err(e) => {
                stats.errors += 1;
                snap.errors.push(format!("{}: {e}", dir.display()));
                continue;
            }
        }
        // Deterministic order: snapshots of an unchanged tree are identical.
        children.sort_by(|a, b| a.0.cmp(&b.0));
        let mut subdirs = Vec::new();

        for (path, md) in children {
            if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                stats.skipped_links += 1;
                continue;
            }
            let Some(rel) = relative(&source, &path) else {
                stats.errors += 1;
                snap.errors.push(format!(
                    "{}: name is not valid Unicode, skipped",
                    path.display()
                ));
                continue;
            };
            let mtime_ns = mtime_ns(&md);
            let attrs = md.file_attributes();

            if md.is_dir() {
                stats.dirs += 1;
                snap.entries.push(Entry {
                    path: rel,
                    kind: Kind::Dir,
                    size: 0,
                    mtime_ns,
                    attrs,
                    chunks: Vec::new(),
                });
                subdirs.push(path);
                continue;
            }

            let size = md.len();
            let reused = match parent_files.get(rel.as_str()) {
                Some(p) if p.size == size && p.mtime_ns == mtime_ns => {
                    let mut all_present = true;
                    for c in &p.chunks {
                        if !repo.has_chunk(c)? {
                            all_present = false;
                            break;
                        }
                    }
                    all_present.then(|| p.chunks.clone())
                }
                _ => None,
            };

            let chunks = match reused {
                Some(c) => {
                    stats.unchanged_files += 1;
                    c
                }
                None => match store_file(repo, &path, size, params, &mut stats) {
                    Ok(c) => c,
                    Err(e) => {
                        stats.errors += 1;
                        snap.errors.push(e.to_string());
                        continue;
                    }
                },
            };

            stats.files += 1;
            stats.bytes += size;
            snap.entries.push(Entry {
                path: rel,
                kind: Kind::File,
                size,
                mtime_ns,
                attrs,
                chunks,
            });
            progress(&Progress {
                stats: &stats,
                current: &path,
            });
        }
        // Reverse so the stack pops them in sorted order.
        stack.extend(subdirs.into_iter().rev());
    }

    snap.files = stats.files;
    snap.dirs = stats.dirs;
    snap.bytes = stats.bytes;
    let id = repo.save_snapshot(&snap)?;
    Ok((id, snap, stats))
}

fn store_file(
    repo: &mut Repo,
    path: &Path,
    size: u64,
    params: crate::repo::ChunkerParams,
    stats: &mut Stats,
) -> Result<Vec<ChunkId>> {
    let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
    let mut chunks = Vec::new();
    let mut read = 0u64;

    let put = |repo: &mut Repo, data: &[u8], stats: &mut Stats| -> Result<ChunkId> {
        let id = ChunkId::of(data);
        let written = repo.put_chunk(id, data)?;
        if written > 0 {
            stats.new_chunks += 1;
            stats.bytes_stored += written;
        }
        Ok(id)
    };

    if size < params.min as u64 {
        // Small file: one chunk, no chunker buffer needed.
        let mut buf = Vec::with_capacity(size as usize);
        file.read_to_end(&mut buf).map_err(|e| Error::io(path, e))?;
        read += buf.len() as u64;
        chunks.push(put(repo, &buf, stats)?);
    } else {
        let cdc = StreamCDC::new(
            file,
            params.min as usize,
            params.avg as usize,
            params.max as usize,
        );
        for chunk in cdc {
            let chunk =
                chunk.map_err(|e| Error::io(path, std::io::Error::other(format!("{e:?}"))))?;
            read += chunk.length as u64;
            chunks.push(put(repo, &chunk.data, stats)?);
        }
    }
    stats.bytes_read += read;
    Ok(chunks)
}

/// `path` relative to `base`, `/`-separated. `None` if not valid Unicode.
fn relative(base: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let mut parts = Vec::new();
    for c in rel.components() {
        parts.push(c.as_os_str().to_str()?);
    }
    Some(parts.join("/"))
}

fn mtime_ns(md: &Metadata) -> i64 {
    match md.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
            Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
        },
        Err(_) => 0,
    }
}

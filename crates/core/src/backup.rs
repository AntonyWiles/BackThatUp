//! Back up one folder into a repository as a new snapshot.

use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use fastcdc::v2020::StreamCDC;

use crate::error::{Error, Result};
use crate::ignore::Ignore;
use crate::repo::{Repo, now_secs};
use crate::snapshot::{ChunkId, Entry, Kind, PartitionInfo, Snapshot};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// A file modified this close to (or after) the start of the previous
/// backup may have been written again, at the same size, within the same
/// clock tick after that backup read it. Its size and time then match while
/// its content doesn't, so it is re-read instead of trusted. Covers the
/// ~16 ms Windows clock tick and the 2-second times of FAT/exFAT drives.
/// Mirror and sync use the same rule.
pub const RACY_WINDOW_NS: i64 = 3_000_000_000;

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
    /// The chunks this run added to the repository, with their lengths:
    /// all a compare with the source needs to read back.
    pub new_ids: HashMap<ChunkId, u64>,
    /// Bytes written to the repository (after dedup and compression).
    pub bytes_stored: u64,
    pub skipped_links: u64,
    /// Files and folders left out by ignore rules or the size limit.
    pub excluded: u64,
    pub errors: u64,
    /// Temporary files from an earlier, interrupted run that were cleaned up.
    pub stray_temp_files: usize,
    /// Files whose data from the previous snapshot had gone missing from the
    /// repository and was stored again, because the file still holds it.
    /// Anything above 0 means the destination lost data (a failing disk, or
    /// files deleted from it).
    pub restored_files: u64,
}

/// Where and when a backup reads its files.
#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Read the files from here instead of from the source, for example a
    /// Volume Shadow Copy of it. Paths, errors and the snapshot still name
    /// the source.
    pub read_from: Option<PathBuf>,
    /// When the data in `read_from` was frozen (Unix nanoseconds). Recorded
    /// as the snapshot's start time, so the next backup's unchanged-file
    /// check is measured from the moment the data was really read.
    pub taken_ns: Option<u64>,
    /// Partition and volume metadata to attach to the snapshot (for full
    /// partition backups in file mode).
    pub partition: Option<PartitionInfo>,
}

pub struct Progress<'a> {
    pub stats: &'a Stats,
    pub current: &'a Path,
}

/// Back up `source` into `repo`. Unchanged files (same size and modified
/// time as in the previous snapshot of the same source, and modified safely
/// before that snapshot started) are not re-read.
/// Anything `ignore` matches is left out.
pub fn backup(
    repo: &mut Repo,
    source: &Path,
    ignore: &Ignore,
    progress: &mut dyn FnMut(&Progress),
) -> Result<(String, Snapshot, Stats)> {
    backup_with(repo, source, ignore, &Options::default(), progress)
}

/// [`backup`], reading from somewhere else (see [`Options`]).
pub fn backup_with(
    repo: &mut Repo,
    source: &Path,
    ignore: &Ignore,
    opts: &Options,
    progress: &mut dyn FnMut(&Progress),
) -> Result<(String, Snapshot, Stats)> {
    let _lock = repo.lock("backup")?;
    let mut stats = Stats {
        stray_temp_files: repo.remove_stray_temp_files()?,
        ..Default::default()
    };
    match run(repo, source, ignore, opts, &mut stats, progress) {
        Ok((id, snap)) => {
            repo.log(&summary(&id, &snap, &stats));
            Ok((id, snap, stats))
        }
        Err(e) => {
            // Let queued chunks finish while the lock is still held. They
            // are unused now; a prune removes them.
            let _ = repo.flush();
            repo.log(&format!("backup of {} FAILED: {e}", source.display()));
            Err(e)
        }
    }
}

fn summary(id: &str, snap: &Snapshot, s: &Stats) -> String {
    let mut m = format!(
        "backup {} of {}{}: {} files, {} folders, {} bytes; {} unchanged, {} bytes read, {} new chunks, {} bytes written, {} excluded, {} errors",
        &id[..12],
        snap.source,
        if snap.vss { " (shadow copy)" } else { "" },
        s.files,
        s.dirs,
        s.bytes,
        s.unchanged_files,
        s.bytes_read,
        s.new_chunks,
        s.bytes_stored,
        s.excluded,
        snap.errors.len()
    );
    if s.restored_files > 0 {
        m.push_str(&format!(
            "
  WARNING: the repository had lost the data of {} files; stored again from the originals",
            s.restored_files
        ));
        for f in &snap.restored {
            m.push_str(&format!(
                "
  stored again: {f}"
            ));
        }
    }
    if s.stray_temp_files > 0 {
        m.push_str(&format!(
            "
  cleaned up {} temporary files from an interrupted run",
            s.stray_temp_files
        ));
    }
    for e in &snap.errors {
        m.push_str(&format!(
            "
  skipped: {e}"
        ));
    }
    m
}

fn run(
    repo: &mut Repo,
    source: &Path,
    ignore: &Ignore,
    opts: &Options,
    stats: &mut Stats,
    progress: &mut dyn FnMut(&Progress),
) -> Result<(String, Snapshot)> {
    let source = std::path::absolute(source).map_err(|e| Error::io(source, e))?;
    // A source read only from elsewhere (inside a virtual disk) needn't exist itself.
    let source_md = fs::metadata(opts.read_from.as_deref().unwrap_or(&source)).map_err(|e| Error::io(&source, e))?;
    if !source_md.is_dir() {
        return Err(Error::Invalid(format!(
            "{} is not a folder",
            source.display()
        )));
    }
    let source_str = source.to_string_lossy().into_owned();
    // The folder actually read, and how to name what is in it.
    let root = opts.read_from.clone().unwrap_or_else(|| source.clone());
    if opts.read_from.is_some() && !fs::metadata(&root).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(Error::Invalid(format!(
            "{} is not in the shadow copy ({})",
            source.display(),
            root.display()
        )));
    }
    let shown = |p: &Path| -> PathBuf {
        match p.strip_prefix(&root) {
            Ok(rest) if opts.read_from.is_some() => source.join(rest),
            _ => p.to_path_buf(),
        }
    };

    // Previous snapshot of the same folder, for skipping unchanged files.
    let parent = repo
        .snapshots()?
        .into_iter()
        .rev()
        .find(|(_, s)| s.source.eq_ignore_ascii_case(&source_str))
        .map(|(_, s)| s);
    // Files with an mtime from here on are "racy" (see RACY_WINDOW_NS).
    let racy_from: i64 = parent
        .as_ref()
        .map(|s| {
            let start = if s.time_ns > 0 {
                s.time_ns as i64
            } else {
                (s.time as i64).saturating_mul(1_000_000_000)
            };
            start.saturating_sub(RACY_WINDOW_NS)
        })
        .unwrap_or(i64::MIN);
    let parent_files: HashMap<&str, &Entry> = parent
        .iter()
        .flat_map(|s| s.entries.iter())
        .filter(|e| e.kind == Kind::File)
        .map(|e| (e.path.as_str(), e))
        .collect();

    let (time, time_ns) = match opts.taken_ns {
        Some(ns) => (ns / 1_000_000_000, ns),
        None => (now_secs(), crate::repo::now_ns()),
    };
    let mut snap = Snapshot {
        time,
        time_ns,
        vss: opts.read_from.is_some(),
        partition: opts.partition.clone(),
        image: None,
        host: std::env::var("COMPUTERNAME").unwrap_or_default(),
        source: source_str,
        files: 0,
        dirs: 0,
        bytes: 0,
        excluded: 0,
        ignore: ignore.clone(),
        errors: Vec::new(),
        restored: Vec::new(),
        entries: Vec::new(),
    };
    let params = repo.config.chunker;

    let mut stack: Vec<PathBuf> = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let mut children: Vec<(PathBuf, Metadata)> = Vec::new();
        match fs::read_dir(&dir) {
            Ok(rd) => {
                for ent in rd {
                    match ent.and_then(|e| e.metadata().map(|m| (e.path(), m))) {
                        Ok(pm) => children.push(pm),
                        Err(e) => {
                            stats.errors += 1;
                            snap.errors.push(format!("{}: {e}", shown(&dir).display()));
                        }
                    }
                }
            }
            Err(e) => {
                stats.errors += 1;
                snap.errors.push(format!("{}: {e}", shown(&dir).display()));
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
            let Some(rel) = relative(&root, &path) else {
                stats.errors += 1;
                snap.errors.push(format!(
                    "{}: name is not valid Unicode, skipped",
                    shown(&path).display()
                ));
                continue;
            };
            if ignore.excluded(&rel, md.is_dir(), md.len()) {
                stats.excluded += 1;
                continue;
            }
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

            let mut size = md.len();
            // Chunks the previous snapshot's copy of this file needs that
            // are gone from the repository. If this run stores any of them
            // again (same content, same chunk), the repository had lost
            // them: say so, however the file came to be read.
            let parent = parent_files.get(rel.as_str());
            let mut lost = Vec::new();
            if let Some(p) = parent {
                for c in &p.chunks {
                    if !repo.has_chunk(c)? {
                        lost.push(*c);
                    }
                }
            }
            let reused = match parent {
                Some(p)
                    if lost.is_empty()
                        && p.size == size
                        && p.mtime_ns == mtime_ns
                        && mtime_ns < racy_from =>
                {
                    Some(p.chunks.clone())
                }
                _ => None,
            };

            let chunks = match reused {
                Some(c) => {
                    stats.unchanged_files += 1;
                    c
                }
                None => match store_file(repo, &path, &shown(&path), size, params, stats, progress) {
                    Ok((c, read)) => {
                        // What was read is what was stored. A folder's
                        // listing can be behind the file itself (NTFS
                        // caught mid-write inside a virtual disk).
                        size = read;
                        if lost.iter().any(|l| c.contains(l)) {
                            stats.restored_files += 1;
                            snap.restored.push(rel.clone());
                        }
                        c
                    }
                    Err(StoreError::Source(e)) => {
                        stats.errors += 1;
                        snap.errors.push(e.to_string());
                        continue;
                    }
                    // A failed write may belong to an earlier file's chunk,
                    // so no file can be trusted to be complete: stop.
                    Err(StoreError::Repo(e)) => return Err(e),
                },
            };

            stats.files += 1;
            stats.bytes += size;
            stats.bytes_stored = repo.written_in_background();
            snap.entries.push(Entry {
                path: rel,
                kind: Kind::File,
                size,
                mtime_ns,
                attrs,
                chunks,
            });
            progress(&Progress {
                stats,
                current: &shown(&path),
            });
        }
        // Reverse so the stack pops them in sorted order.
        stack.extend(subdirs.into_iter().rev());
    }

    snap.files = stats.files;
    snap.dirs = stats.dirs;
    snap.bytes = stats.bytes;
    snap.excluded = stats.excluded;
    // Every chunk must be on disk before a snapshot refers to it.
    stats.bytes_stored = repo.flush()?;
    let id = repo.save_snapshot(&snap)?;
    Ok((id, snap))
}

/// Why a file couldn't be stored.
enum StoreError {
    /// Reading the file failed: skip it, carry on.
    Source(Error),
    /// Writing to the repository failed: the backup can't go on.
    Repo(Error),
}

impl From<Error> for StoreError {
    fn from(e: Error) -> Self {
        StoreError::Source(e)
    }
}

/// Store the file at `path`; errors name it `shown`. Returns its chunks
/// and how many bytes it had.
fn store_file(
    repo: &mut Repo,
    path: &Path,
    shown: &Path,
    size: u64,
    params: crate::repo::ChunkerParams,
    stats: &mut Stats,
    progress: &mut dyn FnMut(&Progress),
) -> std::result::Result<(Vec<ChunkId>, u64), StoreError> {
    let mut file = File::open(path).map_err(|e| Error::io(shown, e))?;
    let mut chunks = Vec::new();
    let mut read = 0u64;

    // Compressing and writing happen on the repo's writer threads.
    let put = |repo: &mut Repo,
               data: Vec<u8>,
               stats: &mut Stats|
     -> std::result::Result<ChunkId, StoreError> {
        let id = ChunkId::of(&data);
        let len = data.len() as u64;
        if repo.queue_chunk(id, data).map_err(StoreError::Repo)? {
            stats.new_chunks += 1;
            stats.new_ids.insert(id, len);
        }
        Ok(id)
    };

    if size < params.min as u64 {
        // Small file: one chunk, no chunker buffer needed.
        let mut buf = Vec::with_capacity(size as usize);
        file.read_to_end(&mut buf).map_err(|e| Error::io(shown, e))?;
        read += buf.len() as u64;
        stats.bytes_read += buf.len() as u64;
        chunks.push(put(repo, buf, stats)?);
    } else {
        let cdc = StreamCDC::new(
            file,
            params.min as usize,
            params.avg as usize,
            params.max as usize,
        );
        // A big file takes a while: report as it is read, not only after.
        const EVERY: u64 = 64 << 20;
        let mut next = EVERY;
        for chunk in cdc {
            let chunk =
                chunk.map_err(|e| Error::io(shown, std::io::Error::other(format!("{e:?}"))))?;
            read += chunk.length as u64;
            stats.bytes_read += chunk.length as u64;
            chunks.push(put(repo, chunk.data, stats)?);
            if read >= next {
                next = read + EVERY;
                progress(&Progress { stats, current: shown });
            }
        }
    }
    Ok((chunks, read))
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

pub fn mtime_ns(md: &Metadata) -> i64 {
    match md.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
            Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
        },
        Err(_) => 0,
    }
}

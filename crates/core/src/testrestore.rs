//! Test restore: prove a snapshot can really be restored, by restoring a
//! random sample of its files and comparing them byte-for-byte with the
//! originals that are still on disk.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::{Error, IoCtx, Result};
use crate::repo::{Repo, now_secs};
use crate::partition::BlockSource;
use crate::restore::restore_file;
use crate::snapshot::{Entry, Kind, Snapshot};

#[derive(Debug, Default, Clone)]
pub struct Report {
    /// Files restored and checked.
    pub checked: usize,
    pub bytes: u64,
    /// Restored and identical to the original.
    pub identical: usize,
    /// The original changed after the backup (size or time differ), so it
    /// can't be compared; the restored copy still matched its own hashes.
    pub changed_since: usize,
    /// The original no longer exists; the restored copy matched its hashes.
    pub original_gone: usize,
    /// Restore failed or the content differs: these are real problems.
    pub failures: Vec<String>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Restore up to `sample` random files (all when `None`) from `snap` and
/// compare them with the originals. With `scratch`, files are really written
/// there (the folder must be new or empty and is deleted afterwards unless
/// `keep`); without it, restored data is compared in memory and nothing is
/// written.
pub fn test_restore(
    repo: &Repo,
    snap: &Snapshot,
    sample: Option<usize>,
    scratch: Option<&Path>,
    keep: bool,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<Report> {
    if snap.image.is_some() {
        return test_restore_image(repo, snap, sample, progress);
    }

    let mut files: Vec<&Entry> = snap
        .entries
        .iter()
        .filter(|e| e.kind == Kind::File)
        .collect();
    if let Some(n) = sample
        && n < files.len()
    {
        shuffle(&mut files, now_secs() ^ u64::from(std::process::id()) << 32);
        files.truncate(n);
        files.sort_by(|a, b| a.path.cmp(&b.path));
    }

    if let Some(dir) = scratch {
        if dir.exists() && fs::read_dir(dir).ctx(dir)?.next().is_some() {
            return Err(Error::Invalid(format!(
                "{} is not empty; test restore needs an empty or new folder",
                dir.display()
            )));
        }
        fs::create_dir_all(dir).ctx(dir)?;
    }

    let mut r = Report::default();
    let total = files.len();
    let source = PathBuf::from(&snap.source);
    for (i, e) in files.iter().enumerate() {
        progress(i + 1, total, &e.path);
        r.checked += 1;
        r.bytes += e.size;
        let original = source.join(e.path.replace('/', "\\"));
        // Restored data is checked a piece at a time: files can be far
        // bigger than memory.
        let outcome = match scratch {
            Some(dir) => {
                let dest = dir.join(format!("{i:06}"));
                let out = restore_file(repo, e, &dest).and_then(|()| {
                    let mut f = File::open(&dest).ctx(&dest)?;
                    let mut buf = vec![0u8; PIECE];
                    check_against_original(&original, e, &mut || {
                        let n = f.read(&mut buf).ctx(&dest)?;
                        Ok((n > 0).then(|| buf[..n].to_vec()))
                    })
                });
                // Read-only copies would block cleaning up the scratch folder.
                if let Ok(md) = fs::metadata(&dest) {
                    let mut perm = md.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = fs::set_permissions(&dest, perm);
                }
                out
            }
            None => {
                let mut ids = e.chunks.iter();
                check_against_original(&original, e, &mut || {
                    ids.next().map(|id| repo.get_chunk(id)).transpose()
                })
            }
        };
        match outcome {
            Err(err) => r.failures.push(format!("{}: restore failed: {err}", e.path)),
            Ok(Compare::WrongLength(n)) => r.failures.push(format!(
                "{}: restored {n} bytes, expected {}",
                e.path, e.size
            )),
            Ok(Compare::Identical) => r.identical += 1,
            Ok(Compare::Changed) => r.changed_since += 1,
            Ok(Compare::Gone) => r.original_gone += 1,
            Ok(Compare::Differs(at)) => r.failures.push(format!(
                "{}: restored copy differs from the unchanged original at byte {at}",
                e.path
            )),
        }
    }

    if let Some(dir) = scratch
        && !keep
    {
        let _ = fs::remove_dir_all(dir);
    }
    repo.log(&format!(
        "test restore of {} files ({} bytes) from {}: {} identical, {} changed since, {} gone, {} FAILED{}",
        r.checked,
        r.bytes,
        snap.source,
        r.identical,
        r.changed_since,
        r.original_gone,
        r.failures.len(),
        r.failures.iter().map(|f| format!("\n  {f}")).collect::<String>()
    ));
    Ok(r)
}

/// Check every file of `snap` against the source as it was read during the
/// backup: each chunk is read back from the backup once, decompressed and
/// re-hashed, and must match the hash taken from the source's bytes; each
/// file's chunks must add up to its size. The source isn't read again, so
/// this costs one read of the backup. Returns the report and the chunks that
/// read back correctly (a full check in the same run needn't read them again).
pub fn check_against_source(
    repo: &Repo,
    snap: &Snapshot,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(Report, std::collections::HashSet<crate::snapshot::ChunkId>)> {
    check_new_against_source(repo, snap, None, progress)
}

/// [`check_against_source`], limited to the chunks in `only` when given:
/// the data a backup run wrote (each chunk with its length). Everything else in the snapshot was already
/// in the backup before this run (and checked when it was written), so an
/// incremental run reads back only what it added. Files with none of those
/// chunks aren't checked; a file with some is checked on those chunks only.
pub fn check_new_against_source(
    repo: &Repo,
    snap: &Snapshot,
    only: Option<&std::collections::HashMap<crate::snapshot::ChunkId, u64>>,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(Report, std::collections::HashSet<crate::snapshot::ChunkId>)> {
    use std::collections::{HashMap, HashSet};
    if snap.image.is_some() {
        let r = test_restore_image(repo, snap, None, &mut |_, _, _| {})?;
        return Ok((r, HashSet::new()));
    }
    let wanted = |id: &crate::snapshot::ChunkId| only.is_none_or(|o| o.contains_key(id));
    let files: Vec<&Entry> = snap
        .entries
        .iter()
        .filter(|e| e.kind == Kind::File && (only.is_none() || e.chunks.iter().any(wanted)))
        .collect();
    let mut seen = HashSet::new();
    let ids: Vec<_> = files
        .iter()
        .flat_map(|e| e.chunks.iter().copied())
        .filter(|id| wanted(id) && seen.insert(*id))
        .collect();
    // Progress counts the bytes read back, so the total is what will be read.
    let total: u64 = match only {
        Some(o) => ids.iter().filter_map(|id| o.get(id)).sum(),
        None => files.iter().map(|e| e.size).sum(),
    };
    // Chunk -> its length, or why it can't be read back.
    let mut read: HashMap<_, std::result::Result<u64, String>> = HashMap::with_capacity(ids.len());
    let mut done = 0u64;
    repo.read_chunks(&ids, &mut |_, id, r| {
        let r = r.map(|d| d.len() as u64).map_err(|e| e.to_string());
        if let Ok(n) = r {
            done += n;
            progress(done.min(total), total);
        }
        read.insert(*id, r);
    })?;
    let mut r = Report::default();
    for e in &files {
        r.checked += 1;
        r.bytes += e.size;
        let mut len = 0u64;
        let mut bad = None;
        // A file that also holds older chunks can't be summed up to its
        // size without reading them; its new chunks are still checked.
        let whole = e.chunks.iter().all(wanted);
        for id in e.chunks.iter().filter(|id| wanted(id)) {
            match read.get(id) {
                Some(Ok(n)) => len += n,
                Some(Err(why)) => {
                    bad = Some(why.clone());
                    break;
                }
                None => {
                    bad = Some(format!("chunk {id} was not read"));
                    break;
                }
            }
        }
        match bad {
            Some(why) => r.failures.push(format!("{}: can't be read back: {why}", e.path)),
            None if whole && len != e.size => r
                .failures
                .push(format!("{}: reads back as {len} bytes, expected {}", e.path, e.size)),
            None => r.identical += 1,
        }
    }
    let good = read.into_iter().filter(|(_, v)| v.is_ok()).map(|(k, _)| k).collect();
    repo.log(&format!(
        "compare with source of {} files ({} bytes) from {}: {} identical, {} FAILED{}",
        r.checked,
        r.bytes,
        snap.source,
        r.identical,
        r.failures.len(),
        r.failures.iter().map(|f| format!("\n  {f}")).collect::<String>()
    ));
    Ok((r, good))
}

/// Sample-verify blocks of a raw partition image snapshot by reading,
/// decompressing and re-hashing each chosen block (checking exact length).
fn test_restore_image(
    repo: &Repo,
    snap: &Snapshot,
    sample: Option<usize>,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<Report> {
    let mut data = crate::partition::ImageData::open(repo, snap)?;
    let mut picks: Vec<usize> = (0..data.len()).collect();
    if let Some(n) = sample
        && n < picks.len()
    {
        shuffle(&mut picks, now_secs() ^ u64::from(std::process::id()) << 32);
        picks.truncate(n);
        picks.sort_unstable();
    }
    let mut r = Report::default();
    let total = picks.len();
    for (i, &b) in picks.iter().enumerate() {
        let (offset, length) = data.block(b);
        let label = format!("offset {offset:#x}");
        progress(i + 1, total, &label);
        r.checked += 1;
        r.bytes += u64::from(length);
        match data.read(b) {
            Ok(_) => r.identical += 1,
            Err(err) => r.failures.push(format!("{label}: restore failed: {err}")),
        }
    }
    repo.log(&format!(
        "test restore of {} image blocks ({} bytes) from {}: {} verified, {} FAILED{}",
        r.checked,
        r.bytes,
        snap.source,
        r.identical,
        r.failures.len(),
        r.failures.iter().map(|f| format!("\n  {f}")).collect::<String>()
    ));
    Ok(r)
}

/// How much of a scratch copy is read at a time.
const PIECE: usize = 1 << 20;

enum Compare {
    Identical,
    /// The original changed after the backup (or can't be read).
    Changed,
    Gone,
    Differs(u64),
    /// The restored data has this many bytes instead of the entry's size.
    WrongLength(u64),
}

/// Read all of the restored data from `next` (each call gives the next
/// piece, `None` at the end) and compare it with the original at `path`,
/// never holding more than one piece of either in memory. The restored data
/// is always read to the end, so every chunk is checked even when the
/// original can't be compared.
fn check_against_original(
    path: &Path,
    e: &Entry,
    next: &mut dyn FnMut() -> Result<Option<Vec<u8>>>,
) -> Result<Compare> {
    let mut orig = match fs::metadata(path) {
        Ok(md) if md.len() == e.size && crate::backup::mtime_ns(&md) == e.mtime_ns => {
            match File::open(path) {
                Ok(f) => Ok(f),
                // Can't read the original (locked...): not a backup problem.
                Err(_) => Err(Compare::Changed),
            }
        }
        Ok(_) => Err(Compare::Changed),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(Compare::Gone),
        Err(_) => Err(Compare::Changed),
    };
    let mut total = 0u64;
    let mut differs: Option<u64> = None;
    let mut theirs = Vec::new();
    while let Some(piece) = next()? {
        if let (Ok(f), None) = (&mut orig, differs) {
            theirs.resize(piece.len(), 0);
            match read_full(f, &mut theirs) {
                Ok(n) => {
                    let same = n.min(piece.len());
                    if let Some(i) = (0..same).find(|&i| piece[i] != theirs[i]) {
                        differs = Some(total + i as u64);
                    } else if n < piece.len() {
                        differs = Some(total + n as u64);
                    }
                }
                Err(_) => orig = Err(Compare::Changed),
            }
        }
        total += piece.len() as u64;
    }
    if total != e.size {
        return Ok(Compare::WrongLength(total));
    }
    let mut f = match orig {
        Ok(f) => f,
        Err(c) => return Ok(c),
    };
    if let Some(at) = differs {
        return Ok(Compare::Differs(at));
    }
    // The original is longer than what was restored.
    let mut one = [0u8; 1];
    match f.read(&mut one) {
        Ok(0) => Ok(Compare::Identical),
        Ok(_) => Ok(Compare::Differs(total)),
        Err(_) => Ok(Compare::Changed),
    }
}

/// Fill `buf` from `f` as far as it goes; fewer bytes only at the end.
fn read_full(f: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(n)
}

/// Fisher-Yates with xorshift: good enough to pick a sample.
fn shuffle<T>(v: &mut [T], seed: u64) {
    let mut x = seed | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::Kind;

    /// Feed `data` to the comparison in pieces of `piece` bytes.
    fn check(path: &Path, e: &Entry, data: &[u8], piece: usize) -> Compare {
        let mut parts = data.chunks(piece).map(<[u8]>::to_vec);
        check_against_original(path, e, &mut || Ok(parts.next())).unwrap()
    }

    #[test]
    fn compares_restored_data_piece_by_piece() {
        let dir = std::env::temp_dir().join(format!("btu-testrestore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.bin");
        let orig: Vec<u8> = (0..10_000u32).map(|i| (i * 7 % 251) as u8).collect();
        fs::write(&path, &orig).unwrap();
        let md = fs::metadata(&path).unwrap();
        let e = Entry {
            path: "f.bin".into(),
            kind: Kind::File,
            size: orig.len() as u64,
            mtime_ns: crate::backup::mtime_ns(&md),
            attrs: 0,
            chunks: Vec::new(),
        };

        for piece in [1, 333, 4096, 10_000, 20_000] {
            assert!(matches!(check(&path, &e, &orig, piece), Compare::Identical));
        }
        let mut bad = orig.clone();
        bad[5_000] ^= 1;
        assert!(matches!(check(&path, &e, &bad, 777), Compare::Differs(5_000)));
        assert!(matches!(check(&path, &e, &orig[..9_000], 777), Compare::WrongLength(9_000)));
        let mut longer = orig.clone();
        longer.push(0);
        assert!(matches!(check(&path, &e, &longer, 777), Compare::WrongLength(10_001)));

        // An original whose size changed can't be compared, but the
        // restored data is still read to the end and its length checked.
        let mut grown = orig.clone();
        grown.push(1);
        fs::write(&path, &grown).unwrap();
        assert!(matches!(check(&path, &e, &orig, 777), Compare::Changed));
        assert!(matches!(check(&path, &e, &orig[..10], 777), Compare::WrongLength(10)));

        fs::remove_file(&path).unwrap();
        assert!(matches!(check(&path, &e, &orig, 777), Compare::Gone));
        let _ = fs::remove_dir_all(&dir);
    }
}

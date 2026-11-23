//! Test restore: prove a snapshot can really be restored, by restoring a
//! random sample of its files and comparing them byte-for-byte with the
//! originals that are still on disk.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::{Error, IoCtx, Result};
use crate::repo::{Repo, now_secs};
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
    if let Some(img) = &snap.image {
        return test_restore_image(repo, snap, img, sample, progress);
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
        let restored = match scratch {
            Some(dir) => {
                let dest = dir.join(format!("{i:06}"));
                let r = restore_file(repo, e, &dest).and_then(|()| fs::read(&dest).ctx(&dest));
                // Read-only copies would block cleaning up the scratch folder.
                if let Ok(md) = fs::metadata(&dest) {
                    let mut perm = md.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = fs::set_permissions(&dest, perm);
                }
                r
            }
            None => read_from_repo(repo, e),
        };
        let data = match restored {
            Ok(d) => d,
            Err(err) => {
                r.failures
                    .push(format!("{}: restore failed: {err}", e.path));
                continue;
            }
        };
        if data.len() as u64 != e.size {
            r.failures.push(format!(
                "{}: restored {} bytes, expected {}",
                e.path,
                data.len(),
                e.size
            ));
            continue;
        }
        match same_as_original(&original, e, &data) {
            Ok(Compare::Identical) => r.identical += 1,
            Ok(Compare::Changed) => r.changed_since += 1,
            Ok(Compare::Gone) => r.original_gone += 1,
            Ok(Compare::Differs(at)) => r.failures.push(format!(
                "{}: restored copy differs from the unchanged original at byte {at}",
                e.path
            )),
            // Can't read the original (locked...): not a backup problem.
            Err(_) => r.changed_since += 1,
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

/// Sample-verify blocks of a raw partition image snapshot by reading,
/// decompressing and re-hashing each chosen block (checking exact length).
fn test_restore_image(
    repo: &Repo,
    snap: &Snapshot,
    img: &crate::snapshot::PartitionImage,
    sample: Option<usize>,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<Report> {
    let mut blocks: Vec<&crate::snapshot::ImageBlock> = img.blocks.iter().collect();
    if let Some(n) = sample
        && n < blocks.len()
    {
        shuffle(&mut blocks, now_secs() ^ u64::from(std::process::id()) << 32);
        blocks.truncate(n);
        blocks.sort_by_key(|b| b.offset);
    }
    let mut r = Report::default();
    let total = blocks.len();
    for (i, b) in blocks.iter().enumerate() {
        let label = format!("offset {:#x}", b.offset);
        progress(i + 1, total, &label);
        r.checked += 1;
        r.bytes += u64::from(b.length);
        match repo.get_chunk(&b.chunk) {
            Ok(data) => {
                if data.len() as u32 != b.length {
                    r.failures.push(format!(
                        "{label}: restored {} bytes, expected {}",
                        data.len(),
                        b.length
                    ));
                } else {
                    r.identical += 1;
                }
            }
            Err(err) => {
                r.failures.push(format!("{label}: restore failed: {err}"));
            }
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

fn read_from_repo(repo: &Repo, e: &Entry) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(e.size as usize);
    for id in &e.chunks {
        out.extend_from_slice(&repo.get_chunk(id)?);
    }
    Ok(out)
}

enum Compare {
    Identical,
    Changed,
    Gone,
    Differs(u64),
}

fn same_as_original(path: &Path, e: &Entry, data: &[u8]) -> std::io::Result<Compare> {
    let md = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Compare::Gone),
        Err(err) => return Err(err),
    };
    if md.len() != e.size || crate::backup::mtime_ns(&md) != e.mtime_ns {
        return Ok(Compare::Changed);
    }
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0usize;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let end = (pos + n).min(data.len());
        if let Some(i) = (0..end - pos).find(|&i| buf[i] != data[pos + i]) {
            return Ok(Compare::Differs((pos + i) as u64));
        }
        if pos + n > data.len() {
            return Ok(Compare::Differs(data.len() as u64));
        }
        pos += n;
    }
    if pos != data.len() {
        return Ok(Compare::Differs(pos as u64));
    }
    Ok(Compare::Identical)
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

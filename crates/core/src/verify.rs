//! Check a repository is complete and undamaged.

use std::collections::HashSet;

use crate::error::Result;
use crate::repo::Repo;
use crate::snapshot::ChunkId;

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub snapshots: usize,
    /// Distinct chunks referenced by at least one snapshot.
    pub referenced: usize,
    /// Chunks present on disk.
    pub stored: usize,
    /// Chunks on disk that no snapshot uses (left by an interrupted backup).
    pub unreferenced: usize,
    /// Referenced but not on disk: affected files can't be restored.
    pub missing: Vec<ChunkId>,
    /// On disk but unreadable or not matching their hash (full check only).
    pub damaged: Vec<(ChunkId, String)>,
    /// Snapshots that couldn't be read.
    pub bad_snapshots: Vec<String>,
    /// Whether chunk contents were read and re-hashed.
    pub full: bool,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.missing.is_empty() && self.damaged.is_empty() && self.bad_snapshots.is_empty()
    }
}

/// Quick check: every chunk a snapshot needs exists. With `full`, every
/// stored chunk is also read back, decompressed and re-hashed.
pub fn verify(
    repo: &mut Repo,
    full: bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Report> {
    let mut report = Report {
        full,
        ..Default::default()
    };

    let mut referenced: HashSet<ChunkId> = HashSet::new();
    match repo.snapshots() {
        Ok(snaps) => {
            report.snapshots = snaps.len();
            for (_, s) in &snaps {
                for e in &s.entries {
                    referenced.extend(e.chunks.iter().copied());
                }
            }
        }
        Err(e) => report.bad_snapshots.push(e.to_string()),
    }

    let stored: HashSet<ChunkId> = repo.chunk_ids()?.clone();
    report.referenced = referenced.len();
    report.stored = stored.len();
    report.unreferenced = stored.difference(&referenced).count();
    report.missing = referenced.difference(&stored).copied().collect();
    report.missing.sort();

    if full {
        let mut ids: Vec<_> = stored.into_iter().collect();
        ids.sort();
        let total = ids.len();
        for (i, id) in ids.iter().enumerate() {
            if let Err(e) = repo.get_chunk(id) {
                report.damaged.push((*id, e.to_string()));
            }
            progress(i + 1, total);
        }
    }
    Ok(report)
}

/// Delete the damaged chunks a full verify found, so the next backup stores
/// them again from the original files (where those still exist and are
/// unchanged). Snapshots that need them stay incomplete until then.
pub fn remove_damaged(repo: &mut Repo, report: &Report) -> Result<usize> {
    let _lock = repo.lock("repair")?;
    let mut n = 0;
    let mut log = String::from("repair: removed damaged chunks");
    for (id, why) in &report.damaged {
        repo.delete_chunk(id)?;
        n += 1;
        log.push_str(&format!(
            "
  {id}: {why}"
        ));
    }
    repo.log(&log);
    Ok(n)
}

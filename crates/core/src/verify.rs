//! Check a repository is complete and undamaged.

use std::collections::{BTreeMap, HashSet};

use crate::container::ContainerReader;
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
    /// Partition image files referenced by a snapshot.
    pub images: usize,
    /// Image files on disk that no snapshot uses.
    pub unreferenced_images: usize,
    /// Referenced image files that are not on disk.
    pub missing_images: Vec<String>,
    /// Image files whose index can't be read, or (full check) with a block
    /// that doesn't read back or match its hash.
    pub damaged_images: Vec<(String, String)>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.missing.is_empty()
            && self.damaged.is_empty()
            && self.bad_snapshots.is_empty()
            && self.missing_images.is_empty()
            && self.damaged_images.is_empty()
    }
}

/// Quick check: every chunk a snapshot needs exists, and every image file it
/// needs exists with a readable index. With `full`, every stored chunk and
/// every image block is also read back, decompressed and re-hashed.
pub fn verify(
    repo: &mut Repo,
    full: bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Report> {
    verify_except(repo, full, &HashSet::new(), progress)
}

/// [`verify`], but a full check doesn't read again the chunks in `checked`
/// (already read back and re-hashed in this run).
pub fn verify_except(
    repo: &mut Repo,
    full: bool,
    checked: &HashSet<ChunkId>,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Report> {
    let mut report = Report {
        full,
        ..Default::default()
    };

    let mut referenced: HashSet<ChunkId> = HashSet::new();
    // Image file name -> blocks its snapshot says it holds.
    let mut images: BTreeMap<String, u64> = BTreeMap::new();
    match repo.snapshots() {
        Ok(snaps) => {
            report.snapshots = snaps.len();
            for (_, s) in &snaps {
                referenced.extend(s.referenced_chunks());
                if let (Some(name), Some(img)) = (s.container(), &s.image) {
                    images.insert(name.to_owned(), img.stored_blocks);
                }
            }
        }
        Err(e) => report.bad_snapshots.push(e.to_string()),
    }

    let stored: HashSet<ChunkId> = repo.chunk_ids()?;
    report.referenced = referenced.len();
    report.stored = stored.len();
    report.unreferenced = stored.difference(&referenced).count();
    report.missing = referenced.difference(&stored).copied().collect();
    report.missing.sort();

    let on_disk: HashSet<String> = repo.image_names()?.into_iter().collect();
    report.images = images.len();
    report.unreferenced_images = on_disk.iter().filter(|n| !images.contains_key(*n)).count();
    let mut readers = Vec::new();
    for (name, blocks) in &images {
        if !on_disk.contains(name) {
            report.missing_images.push(name.clone());
            continue;
        }
        match repo.image_path(name).and_then(|p| ContainerReader::open(&p)) {
            Ok(r) if r.index.len() as u64 != *blocks => report.damaged_images.push((
                name.clone(),
                format!("holds {} blocks, its snapshot expects {blocks}", r.index.len()),
            )),
            Ok(r) => readers.push((name.clone(), r)),
            Err(e) => report.damaged_images.push((name.clone(), e.to_string())),
        }
    }

    if full {
        let ids: Vec<_> = stored.into_iter().filter(|id| !checked.contains(id)).collect();
        let total = ids.len() + readers.iter().map(|(_, r)| r.index.len()).sum::<usize>();
        let mut done = 0;
        repo.read_chunks(&ids, &mut |n, id, r| {
            if let Err(e) = r {
                report.damaged.push((*id, e.to_string()));
            }
            done = n;
            progress(done, total);
        })?;
        report.damaged.sort_by_key(|d| d.0);
        for (name, r) in &mut readers {
            let mut bad = 0usize;
            let mut first = None;
            for i in 0..r.index.len() {
                if let Err(e) = r.read_block(i) {
                    bad += 1;
                    first.get_or_insert(e.to_string());
                }
                done += 1;
                progress(done, total);
            }
            if let Some(e) = first {
                let more = if bad > 1 { format!(" ({bad} bad blocks)") } else { String::new() };
                report.damaged_images.push((name.clone(), format!("{e}{more}")));
            }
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
    repo.delete_chunks(&report.damaged.iter().map(|d| d.0).collect())?;
    for (id, why) in &report.damaged {
        n += 1;
        log.push_str(&format!(
            "
  {id}: {why}"
        ));
    }
    repo.log(&log);
    Ok(n)
}

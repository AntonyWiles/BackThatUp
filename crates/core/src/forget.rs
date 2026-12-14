//! Retention: decide which snapshots to keep, forget the rest, and prune
//! chunks that no remaining snapshot uses.
//!
//! Snapshots are grouped by computer and source folder; each group is handled
//! on its own. Within a group, newest first:
//! - `last N` keeps the N newest snapshots;
//! - `hourly/daily/weekly/monthly/yearly N` keeps the newest snapshot in each
//!   of the N most recent hours/days/... that have a snapshot (local time).
//!
//! A snapshot is kept if any rule keeps it.

use std::collections::{BTreeMap, HashSet};

use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::snapshot::{ChunkId, Snapshot};
use crate::time::Local;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Policy {
    pub last: u32,
    pub hourly: u32,
    pub daily: u32,
    pub weekly: u32,
    pub monthly: u32,
    pub yearly: u32,
}

impl Policy {
    pub fn is_empty(&self) -> bool {
        *self == Policy::default()
    }

    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        for (n, what) in [
            (self.last, "last"),
            (self.hourly, "hourly"),
            (self.daily, "daily"),
            (self.weekly, "weekly"),
            (self.monthly, "monthly"),
            (self.yearly, "yearly"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        parts.join(", ")
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub id: String,
    pub time: u64,
    pub host: String,
    pub source: String,
    /// Why it is kept (`last`, `daily`...). Empty: it will be forgotten.
    pub reasons: Vec<&'static str>,
}

impl Decision {
    pub fn keep(&self) -> bool {
        !self.reasons.is_empty()
    }
}

/// Apply `policy` to `snaps`. Returns one decision per snapshot, grouped by
/// host and source, newest first within each group.
pub fn plan(snaps: &[(String, Snapshot)], policy: &Policy) -> Vec<Decision> {
    let mut groups: BTreeMap<(String, String), Vec<&(String, Snapshot)>> = BTreeMap::new();
    for s in snaps {
        groups
            .entry((s.1.host.to_lowercase(), s.1.source.to_lowercase()))
            .or_default()
            .push(s);
    }

    type Bucket = fn(&Local) -> i64;
    let rules: [(&'static str, u32, Bucket); 5] = [
        ("hourly", policy.hourly, |l| l.days() * 24 + l.hour as i64),
        ("daily", policy.daily, |l| l.days()),
        ("weekly", policy.weekly, |l| l.week()),
        ("monthly", policy.monthly, |l| {
            l.year as i64 * 12 + l.month as i64
        }),
        ("yearly", policy.yearly, |l| l.year as i64),
    ];

    let mut out = Vec::new();
    for (_, mut group) in groups {
        group.sort_by(|a, b| b.1.order().cmp(&a.1.order()).then_with(|| b.0.cmp(&a.0)));
        let mut decisions: Vec<Decision> = group
            .iter()
            .map(|(id, s)| Decision {
                id: id.clone(),
                time: s.time,
                host: s.host.clone(),
                source: s.source.clone(),
                reasons: Vec::new(),
            })
            .collect();

        for d in decisions.iter_mut().take(policy.last as usize) {
            d.reasons.push("last");
        }
        for (name, count, bucket) in rules {
            if count == 0 {
                continue;
            }
            let mut seen = HashSet::new();
            for d in decisions.iter_mut() {
                if seen.len() >= count as usize {
                    break;
                }
                let Some(l) = Local::of(d.time) else { continue };
                if seen.insert(bucket(&l)) {
                    d.reasons.push(name);
                }
            }
        }
        out.extend(decisions);
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct ForgetReport {
    pub decisions: Vec<Decision>,
    pub forgotten: usize,
}

/// Forget the snapshots `policy` doesn't keep. With `dry_run`, only report.
pub fn forget(repo: &mut Repo, policy: &Policy, dry_run: bool) -> Result<ForgetReport> {
    forget_where(repo, policy, dry_run, &|_| true)
}

/// [`forget`], looking only at the snapshots `only` picks; the others are
/// neither reported nor forgotten. For a job sharing a repository: only its
/// own snapshots follow its rules.
pub fn forget_where(
    repo: &mut Repo,
    policy: &Policy,
    dry_run: bool,
    only: &dyn Fn(&Snapshot) -> bool,
) -> Result<ForgetReport> {
    if policy.is_empty() {
        return Err(Error::Invalid(
            "no keep rule given; that would forget every snapshot".into(),
        ));
    }
    let _lock = if dry_run {
        None
    } else {
        Some(repo.lock("forget")?)
    };
    let mut snaps = repo.snapshots()?;
    snaps.retain(|(_, s)| only(s));
    let decisions = plan(&snaps, policy);
    let mut report = ForgetReport {
        decisions,
        forgotten: 0,
    };
    if dry_run {
        return Ok(report);
    }
    let mut log = format!("forget (keep {})", policy.describe());
    for d in report.decisions.iter().filter(|d| !d.keep()) {
        repo.delete_snapshot(&d.id)?;
        report.forgotten += 1;
        log.push_str(&format!(
            "\n  forgot {} from {} of {}",
            &d.id[..12],
            crate::time::format(d.time),
            d.source
        ));
    }
    log.push_str(&format!(
        "\n  {} forgotten, {} kept",
        report.forgotten,
        report.decisions.len() - report.forgotten
    ));
    repo.log(&log);
    Ok(report)
}

#[derive(Debug, Default, Clone)]
pub struct PruneReport {
    pub snapshots: usize,
    pub chunks_kept: usize,
    pub chunks_removed: usize,
    pub bytes_freed: u64,
    pub stray_temp_files: usize,
    /// Partition image files no snapshot used any more.
    pub images_removed: usize,
}

/// Delete every chunk no snapshot refers to, and leftover temporary files.
/// Refuses to run if any snapshot can't be read: deleting chunks it might
/// need would make the damage permanent.
pub fn prune(
    repo: &mut Repo,
    dry_run: bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<PruneReport> {
    let _lock = repo.lock("prune")?;
    let mut report = PruneReport::default();
    if !dry_run {
        report.stray_temp_files = repo.remove_stray_temp_files()?;
    }

    let snaps = repo.snapshots().map_err(|e| {
        Error::Invalid(format!(
            "prune stopped, nothing deleted: a snapshot can't be read ({e})"
        ))
    })?;
    report.snapshots = snaps.len();
    let mut used: HashSet<ChunkId> = HashSet::new();
    let mut used_images: HashSet<&str> = HashSet::new();
    for (_, s) in &snaps {
        used.extend(s.referenced_chunks());
        used_images.extend(s.container());
    }

    for name in repo.image_names()? {
        if used_images.contains(name.as_str()) {
            continue;
        }
        let p = repo.image_path(&name)?;
        report.bytes_freed += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        if !dry_run {
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(&p, e)),
            }
        }
        report.images_removed += 1;
    }

    let mut unused: Vec<ChunkId> = repo
        .chunk_ids()?
        .iter()
        .filter(|id| !used.contains(id))
        .copied()
        .collect();
    unused.sort();
    report.chunks_kept = repo.chunk_ids()?.len() - unused.len();

    let total = unused.len();
    if dry_run {
        for id in &unused {
            report.bytes_freed += repo.chunk_disk_size(id).unwrap_or(0);
        }
    } else if total > 0 {
        progress(0, total);
        report.bytes_freed += repo.delete_chunks(&unused.iter().copied().collect())?;
    }
    report.chunks_removed = total;
    progress(total, total);
    if !dry_run {
        repo.log(&format!(
            "prune: removed {} unused chunks and {} image files ({} bytes), kept {} chunks, cleaned {} temporary files",
            report.chunks_removed,
            report.images_removed,
            report.bytes_freed,
            report.chunks_kept,
            report.stray_temp_files
        ));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(time: u64, source: &str) -> Snapshot {
        Snapshot {
            time,
            time_ns: 0,
            host: "PC".into(),
            source: source.into(),
            vss: false,
            partition: None,
            image: None,
            files: 0,
            dirs: 0,
            bytes: 0,
            excluded: 0,
            ignore: Default::default(),
            errors: vec![],
            restored: vec![],
            entries: vec![],
        }
    }

    fn kept(policy: Policy, times: &[u64]) -> Vec<u64> {
        let snaps: Vec<_> = times
            .iter()
            .map(|&t| (format!("{t:064}"), snap(t, "C:\\data")))
            .collect();
        let mut k: Vec<u64> = plan(&snaps, &policy)
            .into_iter()
            .filter(Decision::keep)
            .map(|d| d.time)
            .collect();
        k.sort();
        k
    }

    #[test]
    fn keep_last() {
        let p = Policy {
            last: 2,
            ..Default::default()
        };
        assert_eq!(kept(p, &[10, 30, 20, 40]), vec![30, 40]);
    }

    #[test]
    fn keep_daily_takes_newest_per_day() {
        // Noon-ish on three days, two snapshots on the middle day. Use
        // timestamps far enough apart that any time zone keeps them distinct.
        let day = 86_400;
        let base = 1_800_000_000 - 1_800_000_000 % day + day / 2;
        let times = [base, base + day, base + day + 60, base + 2 * day];
        let p = Policy {
            daily: 2,
            ..Default::default()
        };
        assert_eq!(kept(p, &times), vec![base + day + 60, base + 2 * day]);
        let p = Policy {
            daily: 10,
            ..Default::default()
        };
        assert_eq!(kept(p, &times), vec![base, base + day + 60, base + 2 * day]);
    }

    #[test]
    fn groups_are_separate() {
        let snaps = vec![
            ("a".repeat(64), snap(1, "C:\\one")),
            ("b".repeat(64), snap(2, "C:\\two")),
            ("c".repeat(64), snap(3, "c:\\ONE")),
        ];
        let p = Policy {
            last: 1,
            ..Default::default()
        };
        let keep: Vec<_> = plan(&snaps, &p)
            .into_iter()
            .filter(Decision::keep)
            .map(|d| d.time)
            .collect();
        assert_eq!(keep.len(), 2);
        assert!(keep.contains(&2) && keep.contains(&3));
    }
}

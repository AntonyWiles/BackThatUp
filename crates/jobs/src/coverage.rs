//! Which jobs back up a path, and how: the combined view of every job, for
//! the explorer-style "Backup commander" in the window.
//!
//! Built once from the job file ([`Coverage::new`]), then asked about any
//! number of paths ([`Coverage::hits`], [`Coverage::status`]). It works from
//! the job definitions alone (sources, ticked and unticked paths, file types,
//! patterns, size limits and the shared skip list), the same rules a run
//! uses, so it is cheap enough to ask about every row on screen.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use btu_core::Ignore;

use crate::config::{Config, Job, Kind};
use crate::folders;
use crate::selection::{Check, Selection, norm, within};

/// How one job treats a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cover {
    /// Backed up, with everything below it.
    Whole,
    /// Some of what is below it is backed up (a source is inside it, or
    /// something inside it is unticked).
    Part,
    /// Inside a source, but unticked in the job's tree.
    Unticked,
    /// Inside a source, but a file type, pattern or size limit of the job
    /// leaves it out.
    Rule,
    /// Inside a source, but the shared skip list leaves it out.
    Shared,
}

impl Cover {
    /// Something of it gets backed up.
    pub fn backs_up(self) -> bool {
        matches!(self, Cover::Whole | Cover::Part)
    }

    pub fn word(self) -> &'static str {
        match self {
            Cover::Whole => "Backed up",
            Cover::Part => "Partly backed up",
            Cover::Unticked => "Excluded (unticked)",
            Cover::Rule => "Excluded by a rule",
            Cover::Shared => "Excluded (shared exclusions)",
        }
    }
}

/// One job's say about a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Index into the config's jobs.
    pub job: usize,
    pub cover: Cover,
    /// The job's source the path is in (or, for [`Cover::Part`] above a
    /// source, the first source below it).
    pub source: String,
}

/// All jobs together on one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// An enabled job backs all of it up.
    Backed,
    /// Enabled jobs back some of it up.
    Partly,
    /// Inside what enabled jobs back up, but every one of them leaves it out.
    Excluded,
    /// Only jobs that are switched off would back it up.
    Off,
    /// No job backs it up.
    None,
}

impl Status {
    pub fn word(self) -> &'static str {
        match self {
            Status::Backed => "Backed up",
            Status::Partly => "Partly backed up",
            Status::Excluded => "Excluded",
            Status::Off => "Job off",
            Status::None => "Not backed up",
        }
    }
}

struct Source {
    path: String,
    /// The job's own rules in this source (types, patterns, size, unticked).
    own: Ignore,
    /// The shared skip list as it applies in this source (empty when the
    /// job doesn't use it).
    shared: Ignore,
}

struct JobRules {
    enabled: bool,
    sel: Selection,
    sources: Vec<Source>,
}

pub struct Coverage {
    jobs: Vec<JobRules>,
    /// The shared skip list's paths, and its types, patterns and size
    /// limit, for paths no job holds.
    skip_paths: Vec<String>,
    skip_rules: Ignore,
}

impl Coverage {
    pub fn new(cfg: &Config) -> Coverage {
        Coverage::with_mounts(cfg, &HashMap::new())
    }

    /// [`Coverage::new`], with the drive roots each whole-disk partition job
    /// (by name) took in its newest backup: a `disk:` source names no path,
    /// so what is on the disk is only known from what was backed up.
    pub fn with_mounts(cfg: &Config, mounts: &HashMap<String, Vec<String>>) -> Coverage {
        let jobs = cfg
            .jobs
            .iter()
            .map(|j| {
                // A partition job's sources, as paths, are its drive roots;
                // its rules apply in each, as a run applies them per volume.
                let sel = match j.kind {
                    Kind::Partition => Selection::new(&partition_roots(j, mounts), &j.skip),
                    // GitHub is no folder on this PC.
                    Kind::Git => Selection::new(
                        &j.sources.iter().filter(|s| !btu_git::is_github(s)).cloned().collect::<Vec<_>>(),
                        &[],
                    ),
                    _ => j.selection(),
                };
                let sources = sel
                    .sources
                    .iter()
                    .map(|s| {
                        let own = j.ignore_for(s).unwrap_or_default();
                        let mut shared = Ignore::new();
                        if j.shared_skip {
                            let _ = cfg.skip.add_to(&mut shared, s);
                        }
                        Source {
                            path: s.clone(),
                            own,
                            shared,
                        }
                    })
                    .collect();
                JobRules {
                    enabled: j.enabled,
                    sel,
                    sources,
                }
            })
            .collect();
        let mut skip_rules = Ignore::new();
        let _ = cfg.skip.add_to(&mut skip_rules, "");
        Coverage {
            jobs,
            skip_paths: cfg.skip.paths.clone(),
            skip_rules,
        }
    }

    /// Is `path` on the shared skip list (a path on it, or inside one, or a
    /// type, pattern or size it leaves out), whatever job holds it? Patterns
    /// count from the drive root.
    pub fn skip_listed(&self, path: &str, dir: bool, size: u64) -> bool {
        if self.skip_paths.iter().any(|s| within(path, s)) {
            return true;
        }
        let path = norm(path);
        let root = match path.get(..3) {
            Some(r) if r.ends_with(":\\") => r.to_string(),
            _ => return false,
        };
        excluded(&self.skip_rules, &path, &root, dir, size)
    }

    /// Every job that has something to say about `path` (it is inside one
    /// of the job's sources, or a source is inside it), in job order.
    pub fn hits(&self, path: &str, dir: bool, size: u64) -> Vec<Hit> {
        let path = norm(path);
        let mut out = Vec::new();
        for (i, j) in self.jobs.iter().enumerate() {
            if let Some(src) = j.sources.iter().find(|s| within(&path, &s.path)) {
                let cover = match j.sel.check(&path) {
                    Check::Off => Cover::Unticked,
                    _ if excluded(&src.own, &path, &src.path, dir, size) => Cover::Rule,
                    _ if excluded(&src.shared, &path, &src.path, dir, size) => Cover::Shared,
                    Check::Partial => Cover::Part,
                    Check::On => Cover::Whole,
                };
                out.push(Hit {
                    job: i,
                    cover,
                    source: src.path.clone(),
                });
            } else if dir
                && let Some(s) = j.sources.iter().find(|s| within(&s.path, &path))
            {
                out.push(Hit {
                    job: i,
                    cover: Cover::Part,
                    source: s.path.clone(),
                });
            }
        }
        out
    }

    /// Is this job switched on?
    pub fn enabled(&self, job: usize) -> bool {
        self.jobs.get(job).is_some_and(|j| j.enabled)
    }

    /// All jobs together.
    pub fn status(&self, hits: &[Hit]) -> Status {
        let on: Vec<&Hit> = hits.iter().filter(|h| self.enabled(h.job)).collect();
        if on.iter().any(|h| h.cover == Cover::Whole) {
            Status::Backed
        } else if on.iter().any(|h| h.cover == Cover::Part) {
            Status::Partly
        } else if !on.is_empty() {
            Status::Excluded
        } else if hits.iter().any(|h| h.cover.backs_up()) {
            Status::Off
        } else {
            Status::None
        }
    }
}

/// The drive roots (`C:\`) a partition job backs up: its lettered sources,
/// and for a whole disk the roots its newest backup took (`mounts`, by job
/// name), since a `disk:` source names no path.
pub fn partition_roots(job: &Job, mounts: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut roots: Vec<String> = job
        .sources
        .iter()
        .filter_map(|s| btu_scan::partitions::normalize_root(s))
        .filter(|r| !r.starts_with(r"\\"))
        .collect();
    // In a disk file: the whole disk, or the partition.
    roots.extend(job.sources.iter().filter_map(|s| crate::vdisk::split(s)).map(|v| v.part_source()));
    if job.sources.iter().any(|s| btu_scan::partitions::parse_disk_source(s).is_some()) {
        for m in mounts.get(&job.name).into_iter().flatten() {
            if !roots.iter().any(|r| r.eq_ignore_ascii_case(m)) {
                roots.push(m.clone());
            }
        }
    }
    roots
}

/// Do the rules leave out `path` or a folder it is in? (A run never goes
/// into a left-out folder, so rules on the folders above count too.)
fn excluded(ig: &Ignore, path: &str, source: &str, dir: bool, size: u64) -> bool {
    if ig.is_empty() {
        return false;
    }
    let rel = rel_to(path, source);
    if rel.is_empty() {
        return false;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    for n in 1..parts.len() {
        if ig.excluded(&parts[..n].join("/"), true, 0) {
            return true;
        }
    }
    ig.excluded(&rel, dir, size)
}

/// `path` relative to `source` (which contains it), `/`-separated.
fn rel_to(path: &str, source: &str) -> String {
    let (p, s) = (norm(path), norm(source));
    p.get(s.len()..)
        .unwrap_or("")
        .trim_start_matches('\\')
        .replace('\\', "/")
}

/// Where the newest backed-up copy of `path` is, for jobs that keep plain
/// copies (mirror, update, sync, plain-folder versions). `None` for jobs
/// that store into a repository, or when there is no copy yet.
pub fn copy_of(job: &Job, source: &str, path: &str) -> Option<PathBuf> {
    if !within(path, source) {
        return None;
    }
    let rel = rel_to(path, source).replace('/', "\\");
    let dest = Path::new(&job.destination);
    let base = match job.kind {
        Kind::Mirror | Kind::Update | Kind::Sync => dest.to_path_buf(),
        Kind::Folders => {
            let lay = folders::layout(Path::new(source)).ok()?;
            folders::restorable(dest, &job.name, std::slice::from_ref(&source.to_string()))
                .into_iter()
                .rev()
                .map(|v| v.path.join(&lay))
                .find(|p| p.is_dir())?
        }
        Kind::Versioned | Kind::Partition | Kind::Git => return None,
    };
    let p = if rel.is_empty() { base } else { base.join(rel) };
    p.exists().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SkipList;

    fn job(name: &str, sources: &[&str], skip: &[&str]) -> Job {
        let mut j: Job = serde_json::from_value(serde_json::json!({
            "name": name,
            "kind": "versioned",
            "sources": sources,
            "destination": "E:\\repo",
        }))
        .unwrap();
        j.skip = skip.iter().map(|s| s.to_string()).collect();
        j
    }

    fn cfg(jobs: Vec<Job>) -> Config {
        Config {
            jobs,
            ..Default::default()
        }
    }

    #[test]
    fn whole_part_and_none() {
        let c = Coverage::new(&cfg(vec![job("docs", &["C:\\Users\\a\\Docs"], &[])]));
        let h = c.hits("C:\\Users\\a\\Docs\\x.txt", false, 5);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].cover, Cover::Whole);
        assert_eq!(c.status(&h), Status::Backed);

        let h = c.hits("C:\\Users", true, 0);
        assert_eq!(h[0].cover, Cover::Part);
        assert_eq!(c.status(&h), Status::Partly);

        let h = c.hits("C:\\Windows", true, 0);
        assert!(h.is_empty());
        assert_eq!(c.status(&h), Status::None);
        // A file can't hold a source.
        assert!(c.hits("C:\\Users\\a", false, 0).is_empty());
    }

    #[test]
    fn unticked_rules_and_shared() {
        let mut j = job("pc", &["C:\\Users"], &["C:\\Users\\a\\AppData"]);
        j.skip_types = vec!["iso".into()];
        j.exclude = vec!["node_modules/".into()];
        let mut c = cfg(vec![j]);
        c.skip = SkipList {
            paths: vec!["C:\\Users\\a\\Downloads".into()],
            ..Default::default()
        };
        let cov = Coverage::new(&c);
        let one = |p: &str, dir: bool| cov.hits(p, dir, 1)[0].cover;
        assert_eq!(one("C:\\Users\\a\\AppData\\Local\\x", false), Cover::Unticked);
        assert_eq!(one("C:\\Users\\a\\disk.ISO", false), Cover::Rule);
        // Rules on a folder above count too.
        assert_eq!(one("C:\\Users\\a\\p\\node_modules\\m\\i.js", false), Cover::Rule);
        assert_eq!(one("C:\\Users\\a\\Downloads\\f.zip", false), Cover::Shared);
        assert_eq!(one("C:\\Users\\a", true), Cover::Part);
        assert_eq!(one("C:\\Users\\a\\Docs\\f.txt", false), Cover::Whole);
        assert_eq!(
            cov.status(&cov.hits("C:\\Users\\a\\disk.iso", false, 1)),
            Status::Excluded
        );
    }

    #[test]
    fn the_shared_skip_list_counts_outside_every_job() {
        let mut c = cfg(vec![]);
        c.skip = SkipList {
            paths: vec!["D:\\Music\\Old".into()],
            types: vec!["iso".into()],
            exclude: vec!["node_modules/".into()],
            ..Default::default()
        };
        let cov = Coverage::new(&c);
        assert!(cov.skip_listed("d:\\music\\old", true, 0));
        assert!(cov.skip_listed("D:\\Music\\Old\\a.mp3", false, 1));
        assert!(cov.skip_listed("E:\\disk.iso", false, 1));
        assert!(cov.skip_listed("E:\\p\\node_modules", true, 0));
        assert!(cov.skip_listed("E:\\p\\node_modules\\m\\i.js", false, 1));
        assert!(!cov.skip_listed("D:\\Music", true, 0));
        assert!(!cov.skip_listed("D:\\Music\\New\\a.mp3", false, 1));
        assert!(!Coverage::new(&cfg(vec![])).skip_listed("D:\\x", true, 0));
    }

    #[test]
    fn many_jobs_combine_and_off_jobs_count_last() {
        let mut off = job("old", &["D:\\Photos"], &[]);
        off.enabled = false;
        let c = Coverage::new(&cfg(vec![
            job("a", &["D:\\Photos"], &["D:\\Photos\\raw"]),
            job("b", &["D:\\"], &[]),
            off,
        ]));
        let h = c.hits("D:\\Photos\\raw\\1.cr2", false, 1);
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].cover, Cover::Unticked);
        assert_eq!(h[1].cover, Cover::Whole);
        assert_eq!(c.status(&h), Status::Backed);

        let c = Coverage::new(&cfg(vec![{
            let mut j = job("old", &["D:\\Photos"], &[]);
            j.enabled = false;
            j
        }]));
        assert_eq!(c.status(&c.hits("D:\\Photos\\1.jpg", false, 1)), Status::Off);
    }

    #[test]
    fn a_partition_job_covers_its_drive_with_its_rules() {
        let mut p = job("sys", &["c:"], &["C:\\Windows"]);
        p.kind = Kind::Partition;
        p.skip_types = vec!["iso".into()];
        p.shared_skip = true;
        let mut disk = job("disk", &["disk:abc"], &[]);
        disk.kind = Kind::Partition;
        let mut c = cfg(vec![p, disk]);
        c.skip = SkipList {
            paths: vec!["C:\\Users\\a\\Downloads".into()],
            ..Default::default()
        };
        let cov = Coverage::new(&c);
        for (f, want) in [
            ("C:\\Users\\a\\x.txt", Cover::Whole),
            ("C:\\Windows\\x.dll", Cover::Unticked),
            ("C:\\a.iso", Cover::Rule),
            ("C:\\Users\\a\\Downloads\\f.zip", Cover::Shared),
        ] {
            let h = cov.hits(f, false, 1);
            assert_eq!(h.len(), 1, "{f}");
            assert_eq!(h[0].cover, want, "{f}");
            assert_eq!(h[0].source, "C:\\");
        }
        assert!(cov.hits("D:\\x", false, 1).is_empty());

        // A whole-disk job covers the drives its newest backup took.
        let m = HashMap::from([("disk".to_string(), vec!["D:\\".to_string()])]);
        let cov = Coverage::with_mounts(&c, &m);
        let h = cov.hits("D:\\x", false, 1);
        assert_eq!((h.len(), h[0].job, h[0].cover), (1, 1, Cover::Whole));
    }

    #[test]
    fn copies_of_mirrored_files() {
        let d = std::env::temp_dir().join(format!("btu-cover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("dst\\sub")).unwrap();
        std::fs::write(d.join("dst\\sub\\f.txt"), b"x").unwrap();
        let mut j = job("m", &["C:\\src"], &[]);
        j.kind = Kind::Mirror;
        j.destination = d.join("dst").to_string_lossy().into_owned();
        assert_eq!(
            copy_of(&j, "C:\\src", "C:\\src\\sub\\f.txt"),
            Some(d.join("dst\\sub\\f.txt"))
        );
        assert_eq!(copy_of(&j, "C:\\src", "C:\\src\\nope.txt"), None);
        // A folder above the source has no copy of its own.
        assert_eq!(copy_of(&j, "C:\\src", "C:\\"), None);
        j.kind = Kind::Versioned;
        assert_eq!(copy_of(&j, "C:\\src", "C:\\src\\sub\\f.txt"), None);
        let _ = std::fs::remove_dir_all(d);
    }
}

//! Versions as plain folders: each run makes `<destination>\<YYYY-MM-DD
//! HHMMSS> [<job>]\` holding an ordinary copy of the sources, readable in
//! Explorer without this app.
//!
//! - Each source is laid out by its full path: `C:\Users\x\Documents` goes to
//!   `<version>\C\Users\x\Documents`, `\\server\share\p` to
//!   `<version>\UNC\server\share\p`.
//! - The folder name ends with the job's name, so several jobs can share one
//!   destination: a job only links against, prunes and cleans up after its
//!   own versions. A second version in the same second gets ` (n)` before
//!   the job name.
//! - Files unchanged since the previous version (same size and modified time,
//!   and, for files modified around the time of that version, the same
//!   bytes) are hard links to the previous version's file, so they take no
//!   extra space. Where hard links can't be made (FAT/exFAT, some network
//!   shares, the link limit) they are copied.
//! - A version is written as `<name>.partial` and renamed when complete,
//!   so a half-written one is never taken for a good one; left-over
//!   `.partial` folders of the job are removed by its next run.
//! - After each run the retention rules (as for versioned jobs, see
//!   [`btu_core::forget`]) delete the job's old versions; its newest is never
//!   deleted.
//! - Versions made before names carried the job ("untagged") are never
//!   deleted, except by [`Opts::adopt`]: when no other plain-folder job uses
//!   the destination, an untagged version holding nothing but this job's
//!   sources is renamed to the job's and from then on is one of its
//!   versions. Untagged versions holding a source are still used to link
//!   against and shown for restoring.

use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};

use btu_core::Ignore;
use btu_core::forget::{self, Policy};
use btu_core::snapshot::Snapshot;
use btu_core::time::Local;

use crate::fsutil::{self, Meta};

/// One finished version folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// The folder name, such as `2026-11-24 020000 [Documents]`.
    pub name: String,
    /// When the run that made it started (Unix seconds).
    pub time: u64,
    pub path: PathBuf,
    /// The job that made it; `None` for versions from before folder names
    /// carried the job.
    pub job: Option<String>,
}

/// How [`run`] works.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opts {
    /// Which versions to keep after the run. Empty: keep all.
    pub retention: Policy,
    /// Re-read each copied file and compare it with the source.
    pub check_copies: bool,
    /// Take over untagged versions that hold only this job's sources, and
    /// remove untagged `.partial` folders. Only when no other plain-folder
    /// job uses the destination.
    pub adopt: bool,
    /// Sources read from somewhere else (a drive a virtual disk's partition
    /// is mounted as): (source, folder to read).
    pub read_from: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    /// The version folder this run made.
    pub version: Option<Version>,
    /// Files copied (new or changed since the previous version).
    pub copied: u64,
    /// Unchanged files hard-linked to the previous version.
    pub linked: u64,
    /// Unchanged files copied in full because a hard link couldn't be made.
    pub link_failed: u64,
    pub dirs: u64,
    pub bytes_copied: u64,
    /// Size of the hard-linked files (space they would have taken).
    pub bytes_linked: u64,
    pub excluded: u64,
    /// Copies read back and compared with the source.
    pub checked: u64,
    /// Old versions deleted by the retention rules.
    pub removed: u64,
    /// Untagged versions renamed to this job's (see [`Opts::adopt`]).
    pub adopted: u64,
    pub errors: Vec<String>,
}

impl Stats {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "version {}: {} copied, {} unchanged (hard-linked), {} written, {} errors",
            self.version.as_ref().map_or("?", |v| v.name.as_str()),
            self.copied,
            self.linked,
            btu_scan::human_bytes(self.bytes_copied),
            self.errors.len()
        );
        if self.link_failed > 0 {
            s.push_str(&format!(
                ", {} unchanged copied in full (no hard links here)",
                self.link_failed
            ));
        }
        if self.checked > 0 {
            s.push_str(&format!(", {} copies checked", self.checked));
        }
        if self.adopted > 0 {
            s.push_str(&format!(", {} untagged versions adopted", self.adopted));
        }
        if self.removed > 0 {
            s.push_str(&format!(", {} old versions removed", self.removed));
        }
        s
    }
}

const PARTIAL: &str = ".partial";
const README: &str = "README.txt";
const README_TEXT: &str = "\
This folder holds backups made by BackThatUp.

Each folder named like 2026-11-24 020000 [Documents] is one backup, named
after the date and time (year-month-day hourminutesecond) it was made and,
in brackets, the job that made it. Inside it are ordinary copies of the
backed-up folders, under the drive letter they came from:
C:\\Users\\you\\Documents is in <date folder>\\C\\Users\\you\\Documents.
Folders on network shares (\\\\server\\share) are under UNC\\server\\share.

To get a file back, open the date folder you want and copy the file out.
You don't need BackThatUp for that.

Files that hadn't changed since the backup before share their space with
that backup's copy (they are \"hard links\"), so each backup only takes the
space of what changed. Deleting a date folder is safe: the others keep
their files. Please don't edit files in here: a file that hasn't changed
between backups is the same file in all of them.

A folder ending in .partial is a backup that didn't finish. BackThatUp
removes it the next time it runs.
";

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Where `source` goes inside a version folder: `C:\a\b` -> `C\a\b`,
/// `\\server\share\p` -> `UNC\server\share\p`.
pub fn layout(source: &Path) -> Result<PathBuf, String> {
    let abs = std::path::absolute(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                    out.push((d as char).to_ascii_uppercase().to_string())
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    out.push("UNC");
                    out.push(server);
                    out.push(share);
                }
                _ => return Err(format!("{}: unsupported kind of path", source.display())),
            },
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("{}: unsupported kind of path", source.display()));
    }
    Ok(out)
}

/// The version folder name for a run started at `t`: `YYYY-MM-DD HHMMSS`.
fn stamp(t: u64) -> String {
    btu_core::time::format(t).replace(':', "")
}

/// A version folder name: the stamp, ` (n)` for the n-th version of the job
/// in that second (n > 1), and ` [job]`.
fn version_name(stamp: &str, n: u32, job: &str) -> String {
    if n > 1 {
        format!("{stamp} ({n}) [{job}]")
    } else {
        format!("{stamp} [{job}]")
    }
}

/// A parsed version folder name.
struct Name {
    local: Local,
    /// The stamp, `YYYY-MM-DD HHMMSS`.
    stamp: String,
    /// 1 without a ` (n)` suffix.
    n: u32,
    job: Option<String>,
}

/// Parse a version folder name: `YYYY-MM-DD HHMMSS`, then ` (n)` when
/// several runs started in the same second, then ` [job]` (missing in
/// untagged versions).
fn parse_name(name: &str) -> Option<Name> {
    let base = name.get(..17)?;
    let mut rest = &name[17..];
    let mut n = 1;
    if let Some(r) = rest.strip_prefix(" (") {
        let end = r.find(')')?;
        let digits = &r[..end];
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        n = digits.parse().ok()?;
        rest = &r[end + 1..];
    }
    let job = match rest {
        "" => None,
        _ => {
            let j = rest.strip_prefix(" [")?.strip_suffix(']')?;
            if j.is_empty() {
                return None;
            }
            Some(j.to_string())
        }
    };
    let b = base.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b' ' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u16> {
        let s = base.get(r)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let l = fsutil::local(
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(13..15)?,
        num(15..17)?,
    )?;
    Some(Name {
        local: l,
        stamp: base.to_string(),
        n,
        job,
    })
}

/// Every finished version in `dest`, whichever job made it, oldest first
/// (newest last).
pub fn list_all(dest: &Path) -> Vec<Version> {
    let mut v: Vec<(u64, u32, Version)> = Vec::new();
    let Ok(rd) = fs::read_dir(dest) else {
        return Vec::new();
    };
    for e in rd.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(p) = parse_name(&name) else {
            continue;
        };
        let Some(time) = fsutil::local_to_unix(&p.local) else {
            continue;
        };
        v.push((
            time,
            p.n,
            Version {
                name,
                time,
                path: e.path(),
                job: p.job,
            },
        ));
    }
    v.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then_with(|| a.2.name.cmp(&b.2.name)));
    v.into_iter().map(|x| x.2).collect()
}

/// The versions `job` made in `dest`, oldest first.
pub fn list(dest: &Path, job: &str) -> Vec<Version> {
    let mut v = list_all(dest);
    v.retain(|v| v.job.as_deref() == Some(job));
    v
}

/// What `job` can restore from: its own versions, and untagged ones holding
/// any of `sources`. Oldest first.
pub fn restorable(dest: &Path, job: &str, sources: &[String]) -> Vec<Version> {
    let lays: Vec<PathBuf> = sources
        .iter()
        .filter_map(|s| layout(Path::new(s)).ok())
        .collect();
    let mut v = list_all(dest);
    v.retain(|v| match &v.job {
        Some(j) => j == job,
        None => lays.iter().any(|l| v.path.join(l).is_dir()),
    });
    v
}

/// Does the version folder `dir` hold some of the sources laid out at
/// `lays`, and nothing else?
fn holds_only(dir: &Path, lays: &[PathBuf]) -> bool {
    fn parts(p: &Path) -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    }
    fn check(dir: &Path, rest: &[&[String]]) -> bool {
        if rest.iter().any(|r| r.is_empty()) {
            return true; // a source's own folder: anything goes inside
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return false;
        };
        let mut any = false;
        for e in rd {
            let Ok(e) = e else { return false };
            let name = e.file_name().to_string_lossy().to_lowercase();
            let next: Vec<&[String]> = rest
                .iter()
                .filter(|r| r[0] == name)
                .map(|r| &r[1..])
                .collect();
            if next.is_empty() || !e.file_type().is_ok_and(|t| t.is_dir()) || !check(&e.path(), &next)
            {
                return false;
            }
            any = true;
        }
        any
    }
    let lays: Vec<Vec<String>> = lays.iter().map(|l| parts(l)).collect();
    let rest: Vec<&[String]> = lays.iter().map(Vec::as_slice).collect();
    !rest.is_empty() && check(dir, &rest)
}

/// Rename the untagged versions in `dest` that hold only `job`'s sources
/// to `job`'s. Returns how many. A version that can't be renamed (in use)
/// stays untagged until the next try.
fn adopt(dest: &Path, job: &str, lays: &[PathBuf]) -> u64 {
    let mut n = 0;
    for v in list_all(dest) {
        if v.job.is_some() || !holds_only(&v.path, lays) {
            continue;
        }
        let Some(p) = parse_name(&v.name) else { continue };
        if rename_version(dest, &v.path, &p.stamp, p.n, job).is_ok() {
            n += 1;
        }
    }
    n
}

/// Rename the version folder `from` to `job`'s name for `stamp`, taking
/// the next free ` (n)` from `n` on.
fn rename_version(dest: &Path, from: &Path, stamp: &str, mut n: u32, job: &str) -> Result<(), String> {
    let mut to = dest.join(version_name(stamp, n, job));
    while to.exists() {
        n += 1;
        to = dest.join(version_name(stamp, n, job));
    }
    fs::rename(from, &to).map_err(|e| format!("{}: {e}", from.display()))
}

/// After a job is renamed: rename its versions in `dest` from `old` to
/// `new`. Returns how many, and the errors.
pub fn retag(dest: &Path, old: &str, new: &str) -> (u64, Vec<String>) {
    let (mut n, mut errors) = (0, Vec::new());
    if old == new {
        return (n, errors);
    }
    for v in list(dest, old) {
        let Some(p) = parse_name(&v.name) else { continue };
        match rename_version(dest, &v.path, &p.stamp, p.n, new) {
            Ok(()) => n += 1,
            Err(e) => errors.push(e),
        }
    }
    (n, errors)
}

/// Remove `job`'s `.partial` folders left by runs that didn't finish, and
/// with `untagged` those from before folder names carried the job.
fn clean_partial(dest: &Path, job: &str, untagged: bool, errors: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dest) else { return };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let ours = name
            .strip_suffix(PARTIAL)
            .and_then(parse_name)
            .is_some_and(|p| match p.job {
                Some(j) => j == job,
                None => untagged,
            });
        if ours
            && e.file_type().is_ok_and(|t| t.is_dir())
            && let Err(err) = fsutil::remove_tree(&e.path())
        {
            errors.push(err);
        }
    }
}

/// Make one new version of `sources` (each with its own ignore rules) in
/// `dest` for the job named `job`, then apply the retention rules to the
/// job's versions.
pub fn run(
    job: &str,
    sources: &[(PathBuf, Ignore)],
    dest: &Path,
    opts: &Opts,
    progress: &mut dyn FnMut(&str),
) -> Result<Stats, String> {
    if job.is_empty() || job.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
        return Err(format!("'{job}' can't be used in a folder name"));
    }
    for (src, _) in sources {
        if fsutil::inside(dest, src) {
            return Err(format!(
                "the destination {} is inside the source {}; it would back itself up",
                dest.display(),
                src.display()
            ));
        }
    }
    let started = now();
    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let mut st = Stats::default();
    clean_partial(dest, job, opts.adopt, &mut st.errors);

    // Walk every source first: a missing one fails the run rather than
    // making a version that silently lacks it.
    let mut trees = Vec::new();
    for (src, ignore) in sources {
        let read = opts.read_from.iter().find(|(s, _)| s == src).map_or_else(|| src.clone(), |(_, r)| r.clone());
        let tree = fsutil::walk(&read, ignore)?;
        trees.push((read, layout(src)?, tree));
    }

    if opts.adopt {
        let lays: Vec<PathBuf> = trees.iter().map(|t| t.1.clone()).collect();
        st.adopted = adopt(dest, job, &lays);
    }

    // What to link against, per source: the newest of the job's versions
    // (or of the untagged ones) that has it.
    let earlier: Vec<Version> = list_all(dest)
        .into_iter()
        .filter(|v| v.job.as_deref().is_none_or(|j| j == job))
        .collect();

    let base = stamp(started);
    let mut n = 1;
    let mut name = version_name(&base, n, job);
    while dest.join(&name).exists() || dest.join(format!("{name}{PARTIAL}")).exists() {
        n += 1;
        name = version_name(&base, n, job);
    }
    let partial = dest.join(format!("{name}{PARTIAL}"));
    fs::create_dir(&partial).map_err(|e| format!("{}: {e}", partial.display()))?;

    for (src, lay, tree) in &trees {
        st.excluded += tree.excluded;
        st.errors.extend(tree.errors.iter().cloned());
        let root = partial.join(lay);
        if let Err(e) = fs::create_dir_all(&root) {
            st.errors.push(format!("{}: {e}", root.display()));
            continue;
        }
        let prev = earlier.iter().rev().find(|v| v.path.join(lay).is_dir());
        let old_root = prev.map(|p| p.path.join(lay));
        // Files modified from here on may have been rewritten at the same
        // size within a clock tick of being copied: compare their bytes.
        let racy_from = prev.map_or(i64::MIN, |p| {
            (p.time as i64)
                .saturating_mul(1_000_000_000)
                .saturating_sub(fsutil::RACY_WINDOW_NS)
        });
        // Folders first (sorted: parents before children), then files.
        for (rel, meta) in tree.entries.values() {
            if meta.dir {
                st.dirs += 1;
                if let Err(e) = fs::create_dir_all(fsutil::join(&root, rel)) {
                    st.errors
                        .push(format!("{}: {e}", fsutil::join(src, rel).display()));
                }
            }
        }
        for (rel, meta) in tree.entries.values().filter(|(_, m)| !m.dir) {
            let from = fsutil::join(src, rel);
            let to = fsutil::join(&root, rel);
            let old = old_root
                .as_ref()
                .map(|r| fsutil::join(r, rel))
                .filter(|o| unchanged(&from, o, meta, racy_from));
            if let Some(old) = old {
                if fs::hard_link(&old, &to).is_ok() {
                    st.linked += 1;
                    st.bytes_linked += meta.size;
                    continue;
                }
                st.link_failed += 1;
            } else {
                st.copied += 1;
            }
            progress(&from.to_string_lossy());
            st.bytes_copied += meta.size;
            let r = fsutil::copy_file(&from, &to).and_then(|()| {
                if opts.check_copies {
                    crate::mirror::check_copy(&from, &to)?;
                    st.checked += 1;
                }
                Ok(())
            });
            if let Err(e) = r {
                st.errors.push(e);
            }
        }
    }

    let done = dest.join(&name);
    fs::rename(&partial, &done).map_err(|e| format!("{}: {e}", done.display()))?;
    st.version = Some(Version {
        name,
        time: started,
        path: done,
        job: Some(job.to_string()),
    });

    let readme = dest.join(README);
    if !readme.exists()
        && let Err(e) = fs::write(&readme, README_TEXT.replace('\n', "\r\n"))
    {
        st.errors.push(format!("{}: {e}", readme.display()));
    }

    if !opts.retention.is_empty() {
        progress("removing old versions");
        let (removed, errors) = prune(dest, job, &opts.retention);
        st.removed = removed;
        st.errors.extend(errors);
    }
    Ok(st)
}

/// Is the source file `from` (with metadata `meta`) the same as the previous
/// version's `old`?
fn unchanged(from: &Path, old: &Path, meta: &Meta, racy_from: i64) -> bool {
    let Ok(md) = fs::metadata(old) else {
        return false;
    };
    let o = Meta::of(&md);
    !o.dir && o.same(meta) && (meta.settled(racy_from) || fsutil::same_content(from, old))
}

/// Delete `job`'s versions in `dest` that `policy` doesn't keep (never its
/// newest). Other jobs' versions and untagged ones are left alone. Returns
/// how many were deleted, and the errors.
pub fn prune(dest: &Path, job: &str, policy: &Policy) -> (u64, Vec<String>) {
    let versions = list(dest, job);
    let mut errors = Vec::new();
    if policy.is_empty() || versions.len() < 2 {
        return (0, errors);
    }
    // Reuse the snapshot selection: one "snapshot" per version folder.
    let snaps: Vec<(String, Snapshot)> = versions
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let s: Snapshot = serde_json::from_value(serde_json::json!({
                "time": v.time,
                // Keeps same-second versions in order.
                "time_ns": v.time as u128 * 1_000_000_000 + i as u128,
                "host": "",
                "source": "",
                "files": 0,
                "dirs": 0,
                "bytes": 0,
                "entries": [],
            }))
            .ok()?;
            Some((v.name.clone(), s))
        })
        .collect();
    if snaps.len() != versions.len() {
        return (0, vec!["could not apply the retention rules".into()]);
    }
    let newest = &versions[versions.len() - 1].name;
    let mut removed = 0;
    for d in forget::plan(&snaps, policy) {
        if d.keep() || &d.id == newest {
            continue;
        }
        let Some(v) = versions.iter().find(|v| v.name == d.id) else {
            continue;
        };
        match fsutil::remove_tree(&v.path) {
            Ok(()) => removed += 1,
            Err(e) => errors.push(e),
        }
    }
    (removed, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_layout() {
        let p = parse_name("2026-11-24 020304").unwrap();
        let l = &p.local;
        assert_eq!(
            (l.year, l.month, l.day, l.hour, l.minute, l.second, p.n, p.job),
            (2026, 11, 24, 2, 3, 4, 1, None)
        );
        assert_eq!(parse_name("2026-11-24 020304 (12)").unwrap().n, 12);
        let p = parse_name("2026-11-24 020304 [Docs]").unwrap();
        assert_eq!((p.n, p.job.as_deref(), p.stamp.as_str()), (1, Some("Docs"), "2026-11-24 020304"));
        let p = parse_name("2026-11-24 020304 (3) [a (2) [b]]").unwrap();
        assert_eq!((p.n, p.job.as_deref()), (3, Some("a (2) [b]")));
        let p = parse_name("2026-11-24 020304 [(2)]").unwrap();
        assert_eq!((p.n, p.job.as_deref()), (1, Some("(2)")));
        for (stamp, n, job) in [("2026-11-24 020304", 1, "x"), ("2026-11-24 020304", 7, "a (2) [b]")] {
            let p = parse_name(&version_name(stamp, n, job)).unwrap();
            assert_eq!((p.stamp.as_str(), p.n, p.job.as_deref()), (stamp, n, Some(job)));
        }
        for bad in [
            "2026-11-24 020304.partial",
            "2026-11-24 020304 [x].partial",
            "2026-13-24 020304",
            "2026-11-24 0203",
            "x",
            "2026-11-24 020304 ()",
            "2026-11-24 020304 []",
            "2026-11-24 020304 [x",
            "2026-11-24 020304x",
            "2026-11-24 020304 (2)x",
        ] {
            assert!(parse_name(bad).is_none(), "{bad}");
        }
        let t = 1_790_000_000;
        let p = parse_name(&stamp(t)).unwrap();
        assert_eq!(fsutil::local_to_unix(&p.local), Some(t));
        assert_eq!(
            layout(Path::new(r"c:\Users\x\Docs")).unwrap(),
            Path::new(r"C\Users\x\Docs")
        );
        assert_eq!(
            layout(Path::new(r"\\srv\share\p")).unwrap(),
            Path::new(r"UNC\srv\share\p")
        );
        assert_eq!(layout(Path::new(r"D:\")).unwrap(), Path::new("D"));
    }
}

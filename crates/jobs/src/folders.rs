//! Versions as plain folders: each run makes `<destination>\<YYYY-MM-DD
//! HHMMSS>\` holding an ordinary copy of the sources, readable in Explorer
//! without this app.
//!
//! - Each source is laid out by its full path: `C:\Users\x\Documents` goes to
//!   `<version>\C\Users\x\Documents`, `\\server\share\p` to
//!   `<version>\UNC\server\share\p`.
//! - Files unchanged since the previous version (same size and modified time,
//!   and, for files modified around the time of that version, the same
//!   bytes) are hard links to the previous version's file, so they take no
//!   extra space. Where hard links can't be made (FAT/exFAT, some network
//!   shares, the link limit) they are copied.
//! - A version is written as `<stamp>.partial` and renamed when complete,
//!   so a half-written one is never taken for a good one; left-over
//!   `.partial` folders are removed by the next run.
//! - After each run the retention rules (as for versioned jobs, see
//!   [`btu_core::forget`]) delete old versions; the newest is never deleted.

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
    /// The folder name, such as `2026-11-24 020000`.
    pub name: String,
    /// When the run that made it started (Unix seconds).
    pub time: u64,
    pub path: PathBuf,
}

/// How [`run`] works.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Opts {
    /// Which versions to keep after the run. Empty: keep all.
    pub retention: Policy,
    /// Re-read each copied file and compare it with the source.
    pub check_copies: bool,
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

Each folder named like 2026-11-24 020000 is one backup, named after the
date and time (year-month-day hourminutesecond) it was made. Inside it are
ordinary copies of the backed-up folders, under the drive letter they came
from: C:\\Users\\you\\Documents is in <date folder>\\C\\Users\\you\\Documents.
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

/// Parse a version folder name: `YYYY-MM-DD HHMMSS`, optionally followed by
/// ` (n)` when several runs started in the same second. Returns the local
/// time and `n` (1 without a suffix).
fn parse_name(name: &str) -> Option<(Local, u32)> {
    let (base, n) = match name.get(17..) {
        Some("") => (name, 1),
        Some(rest) => {
            let n = rest.strip_prefix(" (")?.strip_suffix(')')?;
            if n.is_empty() || !n.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            (&name[..17], n.parse().ok()?)
        }
        None => return None,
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
    Some((l, n))
}

/// The finished versions in `dest`, oldest first (newest last).
pub fn list(dest: &Path) -> Vec<Version> {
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
        let Some((l, n)) = parse_name(&name) else {
            continue;
        };
        let Some(time) = fsutil::local_to_unix(&l) else {
            continue;
        };
        v.push((
            time,
            n,
            Version {
                name,
                time,
                path: e.path(),
            },
        ));
    }
    v.sort_by_key(|a| (a.0, a.1));
    v.into_iter().map(|x| x.2).collect()
}

/// Remove `.partial` folders left by runs that didn't finish.
fn clean_partial(dest: &Path, errors: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dest) else { return };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let is_partial = name
            .strip_suffix(PARTIAL)
            .is_some_and(|base| parse_name(base).is_some());
        if is_partial
            && e.file_type().is_ok_and(|t| t.is_dir())
            && let Err(err) = fsutil::remove_tree(&e.path())
        {
            errors.push(err);
        }
    }
}

/// Make one new version of `sources` (each with its own ignore rules) in
/// `dest`, then apply the retention rules.
pub fn run(
    sources: &[(PathBuf, Ignore)],
    dest: &Path,
    opts: &Opts,
    progress: &mut dyn FnMut(&str),
) -> Result<Stats, String> {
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
    clean_partial(dest, &mut st.errors);

    // Walk every source first: a missing one fails the run rather than
    // making a version that silently lacks it.
    let mut trees = Vec::new();
    for (src, ignore) in sources {
        let tree = fsutil::walk(src, ignore)?;
        trees.push((src, layout(src)?, tree));
    }

    let prev = list(dest).pop();
    // Files modified from here on may have been rewritten at the same size
    // within a clock tick of being copied: compare their bytes.
    let racy_from = prev.as_ref().map_or(i64::MIN, |p| {
        (p.time as i64)
            .saturating_mul(1_000_000_000)
            .saturating_sub(fsutil::RACY_WINDOW_NS)
    });

    let base = stamp(started);
    let mut name = base.clone();
    let mut n = 1;
    while dest.join(&name).exists() || dest.join(format!("{name}{PARTIAL}")).exists() {
        n += 1;
        name = format!("{base} ({n})");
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
        let old_root = prev.as_ref().map(|p| p.path.join(lay));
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
    });

    let readme = dest.join(README);
    if !readme.exists()
        && let Err(e) = fs::write(&readme, README_TEXT.replace('\n', "\r\n"))
    {
        st.errors.push(format!("{}: {e}", readme.display()));
    }

    if !opts.retention.is_empty() {
        progress("removing old versions");
        let (removed, errors) = prune(dest, &opts.retention);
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

/// Delete the versions in `dest` that `policy` doesn't keep (never the
/// newest). Returns how many were deleted, and the errors.
pub fn prune(dest: &Path, policy: &Policy) -> (u64, Vec<String>) {
    let versions = list(dest);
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
        let (l, n) = parse_name("2026-11-24 020304").unwrap();
        assert_eq!(
            (l.year, l.month, l.day, l.hour, l.minute, l.second, n),
            (2026, 11, 24, 2, 3, 4, 1)
        );
        assert_eq!(parse_name("2026-11-24 020304 (12)").unwrap().1, 12);
        for bad in [
            "2026-11-24 020304.partial",
            "2026-13-24 020304",
            "2026-11-24 0203",
            "x",
            "2026-11-24 020304 ()",
        ] {
            assert!(parse_name(bad).is_none(), "{bad}");
        }
        let t = 1_790_000_000;
        let (l, _) = parse_name(&stamp(t)).unwrap();
        assert_eq!(fsutil::local_to_unix(&l), Some(t));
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

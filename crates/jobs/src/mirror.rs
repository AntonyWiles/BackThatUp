//! Mirror: make the destination folder an exact copy of the source.
//!
//! Only files whose size or modified time differ are copied (or, for files
//! modified around the time of the last run, whose bytes differ). Files in the
//! destination that are not in the source are deleted, or, with
//! `keep_deleted`, moved into `.btu-deleted\<time>\` so a mistake in the
//! source can be undone. Anything the ignore rules match is left alone on
//! both sides.
//!
//! Update ([`MirrorOpts::delete_extra`] off) is the same without step 1:
//! new and changed files are copied, and nothing is ever deleted from the
//! destination, so files removed from the source stay there.

use std::fs;
use std::path::{Path, PathBuf};

use btu_core::Ignore;
use serde::{Deserialize, Serialize};

use crate::config::{read_json, write_json};
use crate::fsutil;

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub copied: u64,
    pub updated: u64,
    pub deleted: u64,
    pub renamed: u64,
    pub dirs_created: u64,
    pub unchanged: u64,
    pub bytes_copied: u64,
    pub excluded: u64,
    /// Copies read back and compared with the source (`check_copies`).
    pub checked: u64,
    pub errors: Vec<String>,
    /// Where replaced and deleted files went, if anything was kept.
    pub trash: Option<PathBuf>,
}

impl Stats {
    pub fn summary(&self) -> String {
        format!(
            "{} copied, {} updated, {} deleted, {} unchanged, {} written, {} errors{}",
            self.copied,
            self.updated,
            self.deleted,
            self.unchanged,
            btu_scan::human_bytes(self.bytes_copied),
            self.errors.len(),
            if self.checked > 0 {
                format!(", {} copies checked", self.checked)
            } else {
                String::new()
            }
        )
    }
}

pub fn trash_dir(root: &Path) -> PathBuf {
    let stamp = btu_core::time::format(now())
        .replace([':', '-'], "")
        .replace(' ', "_");
    root.join(fsutil::RESERVED[0]).join(stamp)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Kept in the destination's `.btu-sync` folder between runs.
#[derive(Debug, Default, Serialize, Deserialize)]
struct MirrorState {
    /// When the last run started (ns since the Unix epoch).
    started_ns: i64,
}

fn state_path(dst: &Path) -> PathBuf {
    dst.join(fsutil::RESERVED[1]).join("mirror.json")
}

/// How [`mirror_with`] treats the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorOpts {
    /// Move replaced and deleted files into `.btu-deleted\<time>\`
    /// instead of removing them.
    pub keep_deleted: bool,
    /// Delete what the source doesn't have (mirror). Off: only add new and
    /// changed files, never delete (update).
    pub delete_extra: bool,
    /// Re-read each copied file and compare it with the source.
    pub check_copies: bool,
    /// Count what would change; change nothing.
    pub dry_run: bool,
}

impl Default for MirrorOpts {
    fn default() -> Self {
        MirrorOpts {
            keep_deleted: true,
            delete_extra: true,
            check_copies: false,
            dry_run: false,
        }
    }
}

pub fn mirror(
    src: &Path,
    dst: &Path,
    ignore: &Ignore,
    keep_deleted: bool,
    dry_run: bool,
    progress: &mut dyn FnMut(&Stats, &str),
) -> Result<Stats, String> {
    let opts = MirrorOpts {
        keep_deleted,
        dry_run,
        ..Default::default()
    };
    mirror_with(src, dst, ignore, &opts, progress)
}

/// Mirror (or, with `delete_extra` off, update) `src` into `dst`.
pub fn mirror_with(
    src: &Path,
    dst: &Path,
    ignore: &Ignore,
    opts: &MirrorOpts,
    progress: &mut dyn FnMut(&Stats, &str),
) -> Result<Stats, String> {
    let MirrorOpts {
        keep_deleted,
        delete_extra,
        check_copies,
        dry_run,
    } = *opts;
    fsutil::check_pair(src, dst)?;
    let started = fsutil::now_ns();
    // Source files modified from here on are compared byte for byte rather
    // than trusted on size and time (see `Meta::settled`). With no record of
    // a last run (a destination mirrored by an older version), size and time
    // are trusted as before; this run then leaves a record.
    let racy_from = read_json::<MirrorState>(&state_path(dst))
        .ok()
        .flatten()
        .map(|s| s.started_ns.saturating_sub(fsutil::RACY_WINDOW_NS))
        .unwrap_or(i64::MIN);
    let from = fsutil::walk(src, ignore)?;
    if !dry_run {
        fs::create_dir_all(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    let to = if dst.exists() {
        fsutil::walk(dst, ignore)?
    } else {
        Default::default()
    };
    let mut st = Stats {
        excluded: from.excluded,
        errors: from.errors.clone(),
        ..Default::default()
    };
    st.errors.extend(to.errors.iter().cloned());
    let trash = trash_dir(dst);

    // 1. Remove what shouldn't be there: not in the source, or a file where
    //    the source has a folder (and the reverse).
    let mut dead_dirs = Vec::new();
    for (key, (rel, meta)) in &to.entries {
        let keep = !delete_extra
            || from
                .entries
                .get(key)
                .is_some_and(|(_, m)| m.dir == meta.dir);
        if keep {
            continue;
        }
        if meta.dir {
            dead_dirs.push(rel.clone());
            continue;
        }
        progress(&st, rel);
        st.deleted += 1;
        if dry_run {
            continue;
        }
        let path = fsutil::join(dst, rel);
        let r = if keep_deleted {
            st.trash = Some(trash.clone());
            fsutil::move_to(&path, &trash, rel)
        } else {
            fsutil::remove_file(&path)
        };
        if let Err(e) = r {
            st.errors.push(e);
        }
    }
    if !dry_run {
        st.errors.extend(fsutil::remove_empty_dirs(dst, dead_dirs));
    }

    // 2. Folders first (sorted, so parents come before children), then files.
    for (key, (rel, meta)) in &from.entries {
        let existing = to.entries.get(key).filter(|(_, m)| m.dir == meta.dir);
        if !delete_extra
            && let Some((dst_rel, m)) = to.entries.get(key)
            && m.dir != meta.dir
        {
            // Update never deletes, so a file can't replace a folder (or
            // the reverse).
            st.errors.push(format!(
                "{dst_rel}: a {} in the destination where the source has a {}; left as it is",
                if m.dir { "folder" } else { "file" },
                if meta.dir { "folder" } else { "file" }
            ));
            continue;
        }
        if meta.dir {
            if existing.is_none() {
                st.dirs_created += 1;
                if !dry_run && let Err(e) = fs::create_dir_all(fsutil::join(dst, rel)) {
                    st.errors.push(format!("{rel}: {e}"));
                }
            }
            continue;
        }
        match existing {
            Some((dst_rel, m))
                if m.same(meta)
                    && (meta.settled(racy_from)
                        || fsutil::same_content(
                            &fsutil::join(src, rel),
                            &fsutil::join(dst, dst_rel),
                        )) =>
            {
                st.unchanged += 1;
                if dst_rel != rel {
                    // Same file, different capitalisation: follow the source.
                    st.renamed += 1;
                    if !dry_run
                        && let Err(e) =
                            fs::rename(fsutil::join(dst, dst_rel), fsutil::join(dst, rel))
                    {
                        st.errors.push(format!("{rel}: {e}"));
                    }
                }
            }
            Some((dst_rel, _)) => {
                progress(&st, rel);
                st.updated += 1;
                st.bytes_copied += meta.size;
                if !dry_run {
                    let target = fsutil::join(dst, dst_rel);
                    if keep_deleted {
                        st.trash = Some(trash.clone());
                        if let Err(e) = fsutil::move_to(&target, &trash, dst_rel) {
                            st.errors.push(e);
                            continue;
                        }
                    }
                    if let Err(e) = copy(src, dst, rel, dst_rel, check_copies, &mut st) {
                        st.errors.push(e);
                    }
                }
            }
            None => {
                progress(&st, rel);
                st.copied += 1;
                st.bytes_copied += meta.size;
                if !dry_run && let Err(e) = copy(src, dst, rel, rel, check_copies, &mut st) {
                    st.errors.push(e);
                }
            }
        }
    }
    if !dry_run
        && let Err(e) = write_json(
            &state_path(dst),
            &MirrorState {
                started_ns: started,
            },
        )
    {
        st.errors.push(e);
    }
    Ok(st)
}

fn copy(
    src: &Path,
    dst: &Path,
    rel: &str,
    dst_rel: &str,
    check: bool,
    st: &mut Stats,
) -> Result<(), String> {
    let from = fsutil::join(src, rel);
    let mut to = fsutil::join(dst, dst_rel);
    fsutil::copy_file(&from, &to)?;
    // Renamed in the source by case only and changed: follow the new name.
    if dst_rel != rel {
        let renamed = fsutil::join(dst, rel);
        if fs::rename(&to, &renamed).is_ok() {
            to = renamed;
        }
    }
    if check {
        check_copy(&from, &to)?;
        st.checked += 1;
    }
    Ok(())
}

/// Re-read `from` and its copy `to`; an error if they differ.
pub(crate) fn check_copy(from: &Path, to: &Path) -> Result<(), String> {
    if fsutil::same_content(from, to) {
        Ok(())
    } else {
        Err(format!(
            "{}: the copy does not match the source when read back (or the source changed while it was copied)",
            to.display()
        ))
    }
}

/// Remove `.btu-deleted\<time>` folders under `root` that are at least
/// `days` days old at `now` (Unix seconds). Folders whose names aren't such
/// a time are left alone. Returns how many were removed, and the errors.
pub fn prune_undo(root: &Path, days: u32, now: u64) -> (u64, Vec<String>) {
    let mut removed = 0;
    let mut errors = Vec::new();
    let bin = root.join(fsutil::RESERVED[0]);
    let (Ok(rd), Some(now_l)) = (fs::read_dir(&bin), btu_core::time::Local::of(now)) else {
        return (0, errors);
    };
    let cutoff = fsutil::naive_secs(&now_l) - i64::from(days) * 86_400;
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(t) = undo_stamp(&name) else { continue };
        if fsutil::naive_secs(&t) <= cutoff && e.path().is_dir() {
            match fsutil::remove_tree(&e.path()) {
                Ok(()) => removed += 1,
                Err(err) => errors.push(err),
            }
        }
    }
    // Leave no empty bin behind.
    let _ = fs::remove_dir(&bin);
    (removed, errors)
}

/// The `.btu-deleted\<time>` folders under `root`: name, when (Unix
/// seconds) and path, oldest first.
pub fn undo_folders(root: &Path) -> Vec<(String, u64, PathBuf)> {
    let Ok(rd) = fs::read_dir(root.join(fsutil::RESERVED[0])) else {
        return Vec::new();
    };
    let mut out: Vec<(String, u64, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let t = fsutil::local_to_unix(&undo_stamp(&name)?)?;
            Some((name, t, e.path()))
        })
        .collect();
    out.sort_by_key(|x| x.1);
    out
}

/// The local time in a `.btu-deleted` folder name (`YYYYMMDD_HHMMSS`, see
/// [`trash_dir`]).
fn undo_stamp(name: &str) -> Option<btu_core::time::Local> {
    let b = name.as_bytes();
    if b.len() != 15 || b[8] != b'_' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u16> {
        let s = name.get(r)?;
        s.bytes().all(|c| c.is_ascii_digit()).then(|| s.parse().ok())?
    };
    fsutil::local(
        num(0..4)?,
        num(4..6)?,
        num(6..8)?,
        num(9..11)?,
        num(11..13)?,
        num(13..15)?,
    )
}

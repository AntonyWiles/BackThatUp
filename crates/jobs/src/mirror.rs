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
//!
//! The job's [`Decisions`] can change what happens in each case: files only
//! in the source left out, files only in the destination kept or copied
//! back, a changed file copied only when the source's is newer (or the newer
//! one copied either way), empty folders left out or kept.

use std::fs;
use std::path::{Path, PathBuf};

use btu_core::Ignore;
use serde::{Deserialize, Serialize};

use crate::config::{read_json, write_json};
use crate::fsutil;
use crate::options::{Compare, CopyOpts, Counts, Decisions, Differ, EmptySource, OnlyDest, OnlySource};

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
    /// Files only the source had, and only the destination had.
    pub only_source: u64,
    pub only_dest: u64,
    /// Of the files both had that differed: by modified time only, and by
    /// size.
    pub by_date: u64,
    pub by_size: u64,
    /// Files left as they were because of the job's decisions.
    pub skipped: u64,
    /// Files copied from the destination to the source (decisions: copy
    /// back, or the newer one wins).
    pub copied_back: u64,
    pub errors: Vec<String>,
    /// Where replaced and deleted files went, if anything was kept.
    pub trash: Option<PathBuf>,
}

impl Stats {
    pub fn summary(&self) -> String {
        let mut extra = String::new();
        if self.copied_back > 0 {
            extra.push_str(&format!(", {} copied back to the source", self.copied_back));
        }
        if self.skipped > 0 {
            extra.push_str(&format!(", {} left as they were", self.skipped));
        }
        if self.checked > 0 {
            extra.push_str(&format!(", {} copies checked", self.checked));
        }
        format!(
            "{} copied, {} updated, {} deleted, {} unchanged, {} written, {} errors{extra}",
            self.copied,
            self.updated,
            self.deleted,
            self.unchanged,
            btu_scan::human_bytes(self.bytes_copied),
            self.errors.len(),
        )
    }

    /// For the run history.
    pub fn counts(&self) -> Counts {
        Counts {
            changed: self.copied + self.updated + self.deleted + self.copied_back,
            unchanged: self.unchanged,
            by_date: self.by_date,
            by_size: self.by_size,
            only_source: self.only_source,
            only_dest: self.only_dest,
            deleted: self.deleted,
            bytes: self.bytes_copied,
        }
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
    /// A mirror (deletes what the source doesn't have, unless `decisions`
    /// say otherwise). Off: an update, which only adds new and changed
    /// files.
    pub delete_extra: bool,
    /// Re-read each copied file and compare it with the source.
    pub check_copies: bool,
    /// Count what would change; change nothing.
    pub dry_run: bool,
    /// What happens in each case.
    pub decisions: Decisions,
    /// How files are told apart.
    pub compare: Compare,
    /// How files are copied and deleted.
    pub copy: CopyOpts,
}

impl Default for MirrorOpts {
    fn default() -> Self {
        MirrorOpts {
            keep_deleted: true,
            delete_extra: true,
            check_copies: false,
            dry_run: false,
            decisions: Decisions::default(),
            compare: Compare::default(),
            copy: CopyOpts::default(),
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

/// Does anything under the folder `key` (lowercased) hold a file?
fn has_files(tree: &fsutil::Tree, key: &str) -> bool {
    let prefix = format!("{key}/");
    tree.entries
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .any(|(_, (_, m))| !m.dir)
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
        decisions,
        compare,
        copy: copy_opts,
    } = *opts;
    let del_files = decisions.deletes_extra(delete_extra);
    let del_dirs = decisions.deletes_empty_dirs(delete_extra);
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

    // 1. What only the destination has: not in the source, or a file where
    //    the source has a folder (and the reverse).
    let mut dead_dirs = Vec::new();
    for (key, (rel, meta)) in &to.entries {
        let in_source = from.entries.get(key);
        if in_source.is_some_and(|(_, m)| m.dir == meta.dir) {
            continue;
        }
        if meta.dir {
            if del_dirs || (del_files && in_source.is_some()) {
                dead_dirs.push(rel.clone());
            }
            continue;
        }
        if in_source.is_none() {
            st.only_dest += 1;
        }
        if !del_files {
            if in_source.is_none() && decisions.only_dest == OnlyDest::CopyBack {
                progress(&st, rel);
                st.copied_back += 1;
                st.bytes_copied += meta.size;
                if !dry_run && let Err(e) = copy(dst, src, rel, rel, false, &copy_opts, &mut st) {
                    st.errors.push(e);
                }
            }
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
            fsutil::move_to_with(&path, &trash, rel, &copy_opts)
        } else {
            fsutil::remove_file_with(&path, &copy_opts)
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
        if !del_files
            && let Some((dst_rel, m)) = to.entries.get(key)
            && m.dir != meta.dir
        {
            // Nothing is deleted, so a file can't replace a folder (or the
            // reverse).
            st.errors.push(format!(
                "{dst_rel}: a {} in the destination where the source has a {}; left as it is",
                if m.dir { "folder" } else { "file" },
                if meta.dir { "folder" } else { "file" }
            ));
            continue;
        }
        if meta.dir {
            if existing.is_none() {
                if decisions.empty_source == EmptySource::Skip && !has_files(&from, key) {
                    continue;
                }
                st.dirs_created += 1;
                if !dry_run && let Err(e) = fs::create_dir_all(fsutil::join(dst, rel)) {
                    st.errors.push(format!("{rel}: {e}"));
                }
            }
            continue;
        }
        match existing {
            Some((dst_rel, m)) => {
                let same = if compare.content {
                    m.size == meta.size
                        && fsutil::same_content(&fsutil::join(src, rel), &fsutil::join(dst, dst_rel))
                } else {
                    m.same_with(meta, &compare)
                        && (meta.settled(racy_from)
                            || fsutil::same_content(&fsutil::join(src, rel), &fsutil::join(dst, dst_rel)))
                };
                if same {
                    st.unchanged += 1;
                    if dst_rel != rel {
                        // Same file, different capitalisation: follow the source.
                        st.renamed += 1;
                        if !dry_run
                            && let Err(e) = fs::rename(fsutil::join(dst, dst_rel), fsutil::join(dst, rel))
                        {
                            st.errors.push(format!("{rel}: {e}"));
                        }
                    }
                    continue;
                }
                if m.size != meta.size {
                    st.by_size += 1;
                } else {
                    st.by_date += 1;
                }
                let src_newer = meta.mtime_ns > m.mtime_ns && !compare.same_time(meta.mtime_ns, m.mtime_ns);
                let dst_newer = m.mtime_ns > meta.mtime_ns && !compare.same_time(meta.mtime_ns, m.mtime_ns);
                let action = match decisions.differ {
                    Differ::Replace => 1,
                    Differ::IfNewer if src_newer => 1,
                    Differ::Newer if src_newer => 1,
                    Differ::Newer if dst_newer => -1,
                    _ => 0,
                };
                if action == 0 {
                    st.skipped += 1;
                    continue;
                }
                progress(&st, rel);
                if action < 0 {
                    st.copied_back += 1;
                    st.bytes_copied += m.size;
                    if !dry_run && let Err(e) = copy(dst, src, dst_rel, rel, false, &copy_opts, &mut st) {
                        st.errors.push(e);
                    }
                    continue;
                }
                st.updated += 1;
                st.bytes_copied += meta.size;
                if !dry_run {
                    let target = fsutil::join(dst, dst_rel);
                    if keep_deleted {
                        st.trash = Some(trash.clone());
                        if let Err(e) = fsutil::move_to_with(&target, &trash, dst_rel, &copy_opts) {
                            st.errors.push(e);
                            continue;
                        }
                    }
                    if let Err(e) = copy(src, dst, rel, dst_rel, check_copies, &copy_opts, &mut st) {
                        st.errors.push(e);
                    }
                }
            }
            None => {
                st.only_source += 1;
                if decisions.only_source == OnlySource::Skip {
                    st.skipped += 1;
                    continue;
                }
                progress(&st, rel);
                st.copied += 1;
                st.bytes_copied += meta.size;
                if !dry_run && let Err(e) = copy(src, dst, rel, rel, check_copies, &copy_opts, &mut st) {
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
    o: &CopyOpts,
    st: &mut Stats,
) -> Result<(), String> {
    let from = fsutil::join(src, rel);
    let mut to = fsutil::join(dst, dst_rel);
    fsutil::copy_file_with(&from, &to, o)?;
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

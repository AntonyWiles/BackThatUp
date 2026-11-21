//! Mirror: make the destination folder an exact copy of the source.
//!
//! Only files whose size or modified time differ are copied (or, for files
//! modified around the time of the last run, whose bytes differ). Files in the
//! destination that are not in the source are deleted, or, with
//! `keep_deleted`, moved into `.btu-deleted\<time>\` so a mistake in the
//! source can be undone. Anything the ignore rules match is left alone on
//! both sides.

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
    pub errors: Vec<String>,
    /// Where replaced and deleted files went, if anything was kept.
    pub trash: Option<PathBuf>,
}

impl Stats {
    pub fn summary(&self) -> String {
        format!(
            "{} copied, {} updated, {} deleted, {} unchanged, {} bytes copied, {} errors",
            self.copied,
            self.updated,
            self.deleted,
            self.unchanged,
            self.bytes_copied,
            self.errors.len()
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

pub fn mirror(
    src: &Path,
    dst: &Path,
    ignore: &Ignore,
    keep_deleted: bool,
    dry_run: bool,
    progress: &mut dyn FnMut(&Stats, &str),
) -> Result<Stats, String> {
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
        let keep = from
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
                    if let Err(e) = copy(src, dst, rel, dst_rel) {
                        st.errors.push(e);
                    }
                }
            }
            None => {
                progress(&st, rel);
                st.copied += 1;
                st.bytes_copied += meta.size;
                if !dry_run && let Err(e) = copy(src, dst, rel, rel) {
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

fn copy(src: &Path, dst: &Path, rel: &str, dst_rel: &str) -> Result<(), String> {
    let from = fsutil::join(src, rel);
    let to = fsutil::join(dst, dst_rel);
    fsutil::copy_file(&from, &to)?;
    // Renamed in the source by case only and changed: follow the new name.
    if dst_rel != rel {
        let _ = fs::rename(&to, fsutil::join(dst, rel));
    }
    Ok(())
}

//! Two-way sync between folders A and B.
//!
//! What each side looked like after the last sync is remembered, so for
//! every path it can tell which side changed:
//! - changed on one side only: that change is carried to the other side
//!   (new, edited, or deleted);
//! - changed on both sides: the newer file wins, and the other one is kept
//!   next to it as `name (conflict <time> <side>).ext` (or, with
//!   [`Conflict::Newer`], goes to the undo bin or is overwritten); an edit
//!   beats a delete.
//!
//! The first sync never deletes anything: files on one side are copied to
//! the other, and files on both sides that differ are treated as conflicts.
//! Replaced and deleted files go to `.btu-deleted\<time>\` on their side
//! when `keep_deleted` is on.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use btu_core::Ignore;
use serde::{Deserialize, Serialize};

use crate::config::{Conflict, read_json, write_json};
use crate::fsutil::{self, Meta, Tree};
use crate::mirror::trash_dir;
use crate::options::{Compare, CopyOpts, Counts, Decisions, EmptySource, SyncDeleted};

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    a: String,
    b: String,
    /// Lowercased relative path -> (A side, B side) after the last sync.
    entries: BTreeMap<String, (Meta, Meta)>,
    /// BLAKE3 of files that weren't settled when this was saved (modified
    /// within `RACY_WINDOW_NS` of then, or later): a same-size rewrite in
    /// the same clock tick keeps size and time, so for these the content
    /// decides whether a side changed.
    /// (A side, B side).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    racy: BTreeMap<String, (String, String)>,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub a_to_b: u64,
    pub b_to_a: u64,
    pub deleted_in_a: u64,
    pub deleted_in_b: u64,
    pub conflicts: u64,
    pub unchanged: u64,
    pub bytes_copied: u64,
    pub first_sync: bool,
    /// Files only A had, and only B had (before this run copied them).
    pub only_a: u64,
    pub only_b: u64,
    /// Of the files both had that differed: by modified time only, and by
    /// size.
    pub by_date: u64,
    pub by_size: u64,
    /// Files deleted on one side and copied back to it (decisions: restore).
    pub restored: u64,
    /// Files changed on both sides and left as they were (conflicts: skip).
    pub left: Vec<String>,
    pub errors: Vec<String>,
}

impl Stats {
    pub fn summary(&self) -> String {
        let mut extra = String::new();
        if self.restored > 0 {
            extra.push_str(&format!(", {} deleted files restored", self.restored));
        }
        if !self.left.is_empty() {
            extra.push_str(&format!(
                ", {} changed on both sides and left as they were: {}{}",
                self.left.len(),
                self.left.iter().take(3).cloned().collect::<Vec<_>>().join(", "),
                if self.left.len() > 3 { format!(" and {} more", self.left.len() - 3) } else { String::new() }
            ));
        }
        format!(
            "{} copied A->B, {} copied B->A, {} deleted in A, {} deleted in B, {} conflicts, \
             {} unchanged, {} errors{}{extra}",
            self.a_to_b,
            self.b_to_a,
            self.deleted_in_a,
            self.deleted_in_b,
            self.conflicts,
            self.unchanged,
            self.errors.len(),
            if self.first_sync { " (first sync)" } else { "" }
        )
    }

    /// For the run history.
    pub fn counts(&self) -> Counts {
        let deleted = self.deleted_in_a + self.deleted_in_b;
        Counts {
            changed: self.a_to_b + self.b_to_a + deleted,
            unchanged: self.unchanged,
            by_date: self.by_date,
            by_size: self.by_size,
            only_source: self.only_a,
            only_dest: self.only_b,
            deleted,
            bytes: self.bytes_copied,
        }
    }
}

/// How [`sync_opts`] works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncOpts {
    /// Move replaced and deleted files into `.btu-deleted\<time>\` on
    /// their side instead of removing them.
    pub keep_deleted: bool,
    /// A file changed on both sides.
    pub conflict: Conflict,
    /// Deleted files and empty folders.
    pub decisions: Decisions,
    pub compare: Compare,
    pub copy: CopyOpts,
}

impl Default for SyncOpts {
    fn default() -> Self {
        SyncOpts {
            keep_deleted: true,
            conflict: Conflict::KeepBoth,
            decisions: Decisions::default(),
            compare: Compare::default(),
            copy: CopyOpts::default(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    A,
    B,
}

struct Ctx<'a> {
    a: &'a Path,
    b: &'a Path,
    keep_deleted: bool,
    conflict: Conflict,
    copy: CopyOpts,
    trash_a: PathBuf,
    trash_b: PathBuf,
    st: Stats,
}

impl Ctx<'_> {
    fn root(&self, s: Side) -> &Path {
        if s == Side::A { self.a } else { self.b }
    }

    fn trash(&self, s: Side) -> &Path {
        if s == Side::A {
            &self.trash_a
        } else {
            &self.trash_b
        }
    }

    /// Copy `rel` from side `from` to the other side, keeping the old copy
    /// there if asked.
    fn copy(&mut self, from: Side, rel: &str, dst_rel: Option<&str>, size: u64) {
        let to = if from == Side::A { Side::B } else { Side::A };
        let src = fsutil::join(self.root(from), rel);
        let dst = fsutil::join(self.root(to), dst_rel.unwrap_or(rel));
        if dst.is_file()
            && self.keep_deleted
            && let Err(e) = fsutil::move_to_with(&dst, self.trash(to), dst_rel.unwrap_or(rel), &self.copy)
        {
            self.st.errors.push(e);
            return;
        }
        match fsutil::copy_file_with(&src, &dst, &self.copy) {
            Ok(()) => {
                if from == Side::A {
                    self.st.a_to_b += 1;
                } else {
                    self.st.b_to_a += 1;
                }
                self.st.bytes_copied += size;
                // Follow a capitalisation change.
                if let Some(d) = dst_rel
                    && d != rel
                {
                    let _ = fs::rename(&dst, fsutil::join(self.root(to), rel));
                }
            }
            Err(e) => self.st.errors.push(e),
        }
    }

    fn delete(&mut self, side: Side, rel: &str) {
        let path = fsutil::join(self.root(side), rel);
        let r = if self.keep_deleted {
            fsutil::move_to_with(&path, self.trash(side), rel, &self.copy)
        } else {
            fsutil::remove_file_with(&path, &self.copy)
        };
        match r {
            Ok(()) if side == Side::A => self.st.deleted_in_a += 1,
            Ok(()) => self.st.deleted_in_b += 1,
            Err(e) => self.st.errors.push(e),
        }
    }

    /// Rename the losing side's file to a conflict name, then copy the
    /// winner over.
    fn conflict(&mut self, newer: Side, a_rel: &str, b_rel: &str, sizes: (u64, u64)) {
        self.st.conflicts += 1;
        let winner = match self.conflict {
            Conflict::Source => Side::A,
            Conflict::Dest => Side::B,
            Conflict::Skip => {
                self.st.left.push(a_rel.to_string());
                return;
            }
            Conflict::KeepBoth | Conflict::Newer => newer,
        };
        let size = if winner == Side::A { sizes.0 } else { sizes.1 };
        let loser = if winner == Side::A { Side::B } else { Side::A };
        let loser_rel = if loser == Side::A { a_rel } else { b_rel };
        let winner_rel = if winner == Side::A { a_rel } else { b_rel };
        if self.conflict != Conflict::KeepBoth {
            // The older copy goes to the undo bin (or is overwritten).
            self.copy(winner, winner_rel, Some(loser_rel), size);
            return;
        }
        let path = fsutil::join(self.root(loser), loser_rel);
        let tag = if loser == Side::A { "A" } else { "B" };
        let renamed = conflict_name(&path, tag);
        if let Err(e) = fs::rename(&path, &renamed) {
            self.st.errors.push(format!("{}: {e}", path.display()));
            return;
        }
        self.copy(winner, winner_rel, Some(loser_rel), size);
    }
}

fn conflict_name(path: &Path, side: &str) -> PathBuf {
    let stamp = btu_core::time::format(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
    .replace(':', "");
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut n = 0;
    loop {
        let extra = if n == 0 {
            String::new()
        } else {
            format!(" {n}")
        };
        let p = path.with_file_name(format!("{stem} (conflict {stamp} {side}{extra}){ext}"));
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}

pub fn sync(
    a: &Path,
    b: &Path,
    ignore: &Ignore,
    keep_deleted: bool,
    state_file: &Path,
    progress: &mut dyn FnMut(&str),
) -> Result<Stats, String> {
    sync_with(a, b, ignore, keep_deleted, Conflict::KeepBoth, state_file, progress)
}

/// [`sync`], choosing what happens to a file changed on both sides.
pub fn sync_with(
    a: &Path,
    b: &Path,
    ignore: &Ignore,
    keep_deleted: bool,
    conflict: Conflict,
    state_file: &Path,
    progress: &mut dyn FnMut(&str),
) -> Result<Stats, String> {
    let o = SyncOpts { keep_deleted, conflict, ..Default::default() };
    sync_opts(a, b, ignore, &o, state_file, progress)
}

/// Does anything under the folder `key` (lowercased) hold a file?
fn has_files(tree: &Tree, key: &str) -> bool {
    let prefix = format!("{key}/");
    tree.entries
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .any(|(_, (_, m))| !m.dir)
}

/// [`sync`] with every option.
pub fn sync_opts(
    a: &Path,
    b: &Path,
    ignore: &Ignore,
    o: &SyncOpts,
    state_file: &Path,
    progress: &mut dyn FnMut(&str),
) -> Result<Stats, String> {
    let SyncOpts { keep_deleted, conflict, decisions, compare, copy } = *o;
    let restore = decisions.sync_deleted == SyncDeleted::Restore;
    fsutil::check_pair(a, b)?;
    fsutil::check_pair(b, a)?;
    let started = fsutil::now_ns();
    let ta = fsutil::walk(a, ignore)?;
    let tb = fsutil::walk(b, ignore)?;

    let a_id = a.to_string_lossy().to_lowercase();
    let b_id = b.to_string_lossy().to_lowercase();
    let saved: Saved = read_json(state_file)?
        .filter(|s: &Saved| s.a == a_id && s.b == b_id)
        .unwrap_or_default();
    let first = saved.entries.is_empty();

    // A side that suddenly has nothing, when it used to have files, is far
    // more likely an unplugged drive or a wrong folder than a real wipe.
    for (t, name) in [(&ta, a), (&tb, b)] {
        if !first && t.entries.is_empty() {
            return Err(format!(
                "{} is empty but had files at the last sync; not syncing, so the \
                 other side isn't wiped. Check the drive and folder.",
                name.display()
            ));
        }
    }

    let mut cx = Ctx {
        a,
        b,
        keep_deleted,
        conflict,
        copy,
        trash_a: trash_dir(a),
        trash_b: trash_dir(b),
        st: Stats {
            first_sync: first,
            errors: ta.errors.iter().chain(&tb.errors).cloned().collect(),
            ..Default::default()
        },
    };

    let keys: BTreeSet<&String> = ta
        .entries
        .keys()
        .chain(tb.entries.keys())
        .chain(saved.entries.keys())
        .collect();
    let mut dirs_to_check = Vec::new();

    for key in keys {
        let ea = ta.entries.get(key);
        let eb = tb.entries.get(key);
        let prev = saved.entries.get(key);
        let changed = |cur: Option<&(String, Meta)>, was: Option<Meta>, side: Side| match (
            cur, was,
        ) {
            (None, None) => false,
            (Some((rel, c)), Some(w)) => {
                if c.dir || w.dir {
                    c.dir != w.dir
                } else if !c.same_with(&w, &compare) {
                    true
                } else {
                    // Size and time match; for a file that wasn't settled
                    // last time, check the bytes.
                    saved.racy.get(key).is_some_and(|(ha, hb)| {
                        let (root, h) = if side == Side::A { (a, ha) } else { (b, hb) };
                        fsutil::hash_file(&fsutil::join(root, rel)).as_ref() != Some(h)
                    })
                }
            }
            _ => true,
        };
        let a_changed = changed(ea, prev.map(|p| p.0), Side::A);
        let b_changed = changed(eb, prev.map(|p| p.1), Side::B);
        // Saved as racy with different bytes on each side: not in step.
        let split = saved.racy.get(key).is_some_and(|(ha, hb)| ha != hb);

        match (ea, eb) {
            (Some((ra, ma)), Some((rb, mb))) if ma.dir && mb.dir => {
                let _ = (ra, rb);
            }
            (Some((ra, ma)), Some((rb, mb))) if ma.dir != mb.dir => {
                cx.st.errors.push(format!(
                    "{ra}: a folder on one side and a file on the other; resolve by hand"
                ));
                let _ = rb;
            }
            (Some((ra, ma)), Some((rb, mb))) => {
                // Same size and time on both sides means in step, unless a
                // side is known to have changed since the last sync (a
                // same-tick rewrite keeps the time the other side was given).
                if !compare.content
                    && ma.same_with(mb, &compare)
                    && !(prev.is_some() && (a_changed || b_changed || split))
                {
                    cx.st.unchanged += 1;
                    continue;
                }
                progress(ra);
                if ma.size == mb.size
                    && fsutil::same_content(&fsutil::join(a, ra), &fsutil::join(b, rb))
                {
                    // Same bytes, different times: nothing to copy.
                    cx.st.unchanged += 1;
                    continue;
                }
                if ma.size != mb.size {
                    cx.st.by_size += 1;
                } else {
                    cx.st.by_date += 1;
                }
                // Content compare: a side whose bytes changed counts as
                // changed even when its size and time didn't.
                let (a_changed, b_changed) = if compare.content && !a_changed && !b_changed && prev.is_some() {
                    (true, true)
                } else {
                    (a_changed, b_changed)
                };
                let newer = if ma.mtime_ns >= mb.mtime_ns { Side::A } else { Side::B };
                match (a_changed, b_changed) {
                    (true, false) => cx.copy(Side::A, ra, Some(rb), ma.size),
                    (false, true) => cx.copy(Side::B, rb, Some(ra), mb.size),
                    // Both changed, or first sync.
                    _ => cx.conflict(newer, ra, rb, (ma.size, mb.size)),
                }
            }
            (Some((ra, ma)), None) => {
                progress(ra);
                let deleted_in_b = !first && !a_changed && b_changed;
                if !ma.dir && !deleted_in_b {
                    cx.st.only_a += 1;
                }
                if deleted_in_b && !restore {
                    // Deleted in B, untouched in A: delete in A.
                    if ma.dir {
                        dirs_to_check.push((Side::A, ra.clone()));
                    } else {
                        cx.delete(Side::A, ra);
                    }
                } else if ma.dir {
                    if decisions.empty_source == EmptySource::Skip && !has_files(&ta, key) {
                        continue;
                    }
                    if let Err(e) = fs::create_dir_all(fsutil::join(b, ra)) {
                        cx.st.errors.push(format!("{ra}: {e}"));
                    }
                } else {
                    if deleted_in_b {
                        cx.st.restored += 1;
                    }
                    cx.copy(Side::A, ra, None, ma.size);
                }
            }
            (None, Some((rb, mb))) => {
                progress(rb);
                let deleted_in_a = !first && !b_changed && a_changed;
                if !mb.dir && !deleted_in_a {
                    cx.st.only_b += 1;
                }
                if deleted_in_a && !restore {
                    if mb.dir {
                        dirs_to_check.push((Side::B, rb.clone()));
                    } else {
                        cx.delete(Side::B, rb);
                    }
                } else if mb.dir {
                    if decisions.empty_source == EmptySource::Skip && !has_files(&tb, key) {
                        continue;
                    }
                    if let Err(e) = fs::create_dir_all(fsutil::join(a, rb)) {
                        cx.st.errors.push(format!("{rb}: {e}"));
                    }
                } else {
                    if deleted_in_a {
                        cx.st.restored += 1;
                    }
                    cx.copy(Side::B, rb, None, mb.size);
                }
            }
            (None, None) => {}
        }
    }

    for side in [Side::A, Side::B] {
        let rels: Vec<String> = dirs_to_check
            .iter()
            .filter(|(s, _)| *s == side)
            .map(|(_, r)| r.clone())
            .collect();
        let errs = fsutil::remove_empty_dirs(cx.root(side), rels);
        cx.st.errors.extend(errs);
    }

    // Remember what both sides look like now. Anything modified since
    // shortly before this run started may have been rewritten in the same
    // clock tick as a copy made by it.
    let racy_from = started.saturating_sub(fsutil::RACY_WINDOW_NS);
    let na = fsutil::walk(a, ignore)?;
    let nb = fsutil::walk(b, ignore)?;
    write_json(
        state_file,
        &snapshot_state(a, b, a_id, b_id, &na, &nb, racy_from),
    )?;
    Ok(cx.st)
}

fn snapshot_state(
    a: &Path,
    b: &Path,
    a_id: String,
    b_id: String,
    ta: &Tree,
    tb: &Tree,
    racy_from: i64,
) -> Saved {
    let entries: BTreeMap<String, (Meta, Meta)> = ta
        .entries
        .iter()
        .filter_map(|(k, (ra, ma))| {
            let (rb, mb) = tb.entries.get(k)?;
            let in_step = ma.dir == mb.dir
                && (ma.dir
                    || ma.same(mb)
                    || (ma.size == mb.size
                        && fsutil::same_content(&fsutil::join(a, ra), &fsutil::join(b, rb))));
            in_step.then_some((k.clone(), (*ma, *mb)))
        })
        .collect();
    // Hashed on both sides: a file rewritten between the walk and now would
    // otherwise pass as in step.
    let racy = entries
        .iter()
        .filter(|(_, (ma, mb))| !ma.dir && !(ma.settled(racy_from) && mb.settled(racy_from)))
        .filter_map(|(k, _)| {
            let (ra, _) = ta.entries.get(k)?;
            let (rb, _) = tb.entries.get(k)?;
            let ha = fsutil::hash_file(&fsutil::join(a, ra))?;
            let hb = fsutil::hash_file(&fsutil::join(b, rb))?;
            Some((k.clone(), (ha, hb)))
        })
        .collect();
    Saved {
        a: a_id,
        b: b_id,
        entries,
        racy,
    }
}

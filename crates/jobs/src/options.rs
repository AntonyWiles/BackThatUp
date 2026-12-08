//! How mirror, update and sync jobs decide and copy: what happens to a file
//! in each case, how two files are compared, how files are copied and
//! deleted, and how many runs the history keeps. These options can be a
//! job's own, or a named set several jobs share ([`SharedOptions`]).
//!
//! Also the "include new files / new folders" rule a folder can have
//! ([`NewItems`]), and the counts each run records ([`Counts`], [`RunInfo`]).

use serde::{Deserialize, Serialize};

macro_rules! choice {
    ($(#[$m:meta])* $name:ident { $($(#[$vm:meta])* $v:ident = $s:literal, $words:literal;)+ } default $d:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$vm])* #[serde(rename = $s)] $v,)+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$v),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$v => $s),+ }
            }

            /// What it does, in words.
            pub fn words(self) -> &'static str {
                match self { $($name::$v => $words),+ }
            }

            pub fn parse(s: &str) -> Option<$name> {
                match s.trim().to_ascii_lowercase().as_str() { $($s => Some($name::$v),)+ _ => None }
            }

            /// Every value, as accepted by [`parse`](Self::parse).
            pub fn names() -> String {
                [$($s),+].join(", ")
            }

            fn is_default(&self) -> bool {
                *self == $name::$d
            }
        }
    };
}

choice! {
    /// Mirror and update: a file the source has and the destination doesn't.
    OnlySource {
        #[default]
        Copy = "copy", "copy it to the destination";
        Skip = "skip", "leave it out";
    } default Copy
}

choice! {
    /// Mirror and update: a file the destination has and the source doesn't.
    OnlyDest {
        /// Mirror deletes it, update keeps it.
        #[default]
        Auto = "auto", "as the job type does (a mirror deletes it, a copy of new and changed files keeps it)";
        Delete = "delete", "delete it from the destination";
        Keep = "keep", "leave it in the destination";
        CopyBack = "copyback", "copy it back to the source";
    } default Auto
}

choice! {
    /// Mirror and update: a file both sides have, that differs.
    Differ {
        #[default]
        Replace = "replace", "the source's file replaces the destination's";
        IfNewer = "ifnewer", "the source's file replaces the destination's only if it is newer";
        Newer = "newer", "the newer one replaces the older, whichever side it is on";
        Skip = "skip", "leave both as they are";
    } default Replace
}

choice! {
    /// Mirror and update: an empty folder only the source has.
    EmptySource {
        #[default]
        Create = "create", "make it in the destination";
        Skip = "skip", "leave it out";
    } default Create
}

choice! {
    /// Mirror and update: a folder only the destination has, once its files
    /// are dealt with.
    EmptyDest {
        #[default]
        Auto = "auto", "as for files only in the destination";
        Delete = "delete", "delete it if it is empty";
        Keep = "keep", "leave it";
    } default Auto
}

choice! {
    /// Sync: a file deleted on one side and unchanged on the other.
    SyncDeleted {
        #[default]
        Delete = "delete", "delete it on the other side too";
        Restore = "restore", "copy it back from the other side";
    } default Delete
}

/// What happens to a file or folder in each case.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Decisions {
    #[serde(default, skip_serializing_if = "OnlySource::is_default")]
    pub only_source: OnlySource,
    #[serde(default, skip_serializing_if = "OnlyDest::is_default")]
    pub only_dest: OnlyDest,
    #[serde(default, skip_serializing_if = "Differ::is_default")]
    pub differ: Differ,
    #[serde(default, skip_serializing_if = "EmptySource::is_default")]
    pub empty_source: EmptySource,
    #[serde(default, skip_serializing_if = "EmptyDest::is_default")]
    pub empty_dest: EmptyDest,
    #[serde(default, skip_serializing_if = "SyncDeleted::is_default")]
    pub sync_deleted: SyncDeleted,
}

impl Decisions {
    pub fn is_default(&self) -> bool {
        *self == Decisions::default()
    }

    /// Files only in the destination: delete them? `mirror`: the job is a
    /// mirror (else an update).
    pub fn deletes_extra(&self, mirror: bool) -> bool {
        match self.only_dest {
            OnlyDest::Auto => mirror,
            OnlyDest::Delete => true,
            OnlyDest::Keep | OnlyDest::CopyBack => false,
        }
    }

    /// Folders only in the destination (and left empty): delete them?
    pub fn deletes_empty_dirs(&self, mirror: bool) -> bool {
        match self.empty_dest {
            EmptyDest::Auto => self.deletes_extra(mirror),
            EmptyDest::Delete => true,
            EmptyDest::Keep => false,
        }
    }
}

/// How two files are told apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Compare {
    /// Read both files and compare their bytes when their sizes match,
    /// whatever their modified times say. Slow: every file is read.
    #[serde(default, skip_serializing_if = "is_false")]
    pub content: bool,
    /// Modified times this many seconds apart count as the same.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tolerance_secs: u32,
    /// Times exactly one hour apart count as the same (a daylight saving
    /// change seen differently by two file systems).
    #[serde(default, skip_serializing_if = "is_false")]
    pub ignore_dst: bool,
    /// Times up to 2 seconds apart count as the same when one side only
    /// keeps whole seconds (FAT and exFAT drives).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub fat: bool,
}

impl Default for Compare {
    fn default() -> Self {
        Compare { content: false, tolerance_secs: 0, ignore_dst: false, fat: true }
    }
}

impl Compare {
    pub fn is_default(&self) -> bool {
        *self == Compare::default()
    }

    /// Do two modified times (ns since the Unix epoch) count as the same?
    pub fn same_time(&self, a: i64, b: i64) -> bool {
        if a == b {
            return true;
        }
        let mut d = (a - b).abs();
        const S: i64 = 1_000_000_000;
        if self.ignore_dst && (d - 3600 * S).abs() <= self.slack(a, b) {
            d = (d - 3600 * S).abs();
        }
        d <= self.slack(a, b)
    }

    fn slack(&self, a: i64, b: i64) -> i64 {
        const S: i64 = 1_000_000_000;
        let coarse = a % S == 0 || b % S == 0;
        let fat = if self.fat && coarse { 2 * S } else { 0 };
        (i64::from(self.tolerance_secs) * S).max(fat)
    }
}

/// How files are copied and deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CopyOpts {
    /// Keep the read-only, hidden, system and archive attributes. Off: the
    /// copies get none of them.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub attributes: bool,
    /// Give the copy the original's created time (else: when it was copied).
    #[serde(default, skip_serializing_if = "is_false")]
    pub created: bool,
    /// Give the copy the original's permissions (its access list).
    #[serde(default, skip_serializing_if = "is_false")]
    pub permissions: bool,
    /// Try a file that is locked or can't be read this many more times.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
    /// Seconds to wait before each retry.
    #[serde(default = "five", skip_serializing_if = "is_five")]
    pub retry_wait: u32,
}

impl Default for CopyOpts {
    fn default() -> Self {
        CopyOpts { attributes: true, created: false, permissions: false, retries: 0, retry_wait: 5 }
    }
}

impl CopyOpts {
    pub fn is_default(&self) -> bool {
        *self == CopyOpts::default()
    }
}

/// How many runs a job's history keeps, unless set.
pub const KEEP_RUNS: u32 = 50;

/// The options a job can share with others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Options {
    #[serde(default, skip_serializing_if = "Decisions::is_default")]
    pub decisions: Decisions,
    #[serde(default, skip_serializing_if = "Compare::is_default")]
    pub compare: Compare,
    #[serde(default, skip_serializing_if = "CopyOpts::is_default")]
    pub copy: CopyOpts,
    /// Runs kept in the job's history.
    #[serde(default = "keep_runs", skip_serializing_if = "is_keep_runs")]
    pub keep_runs: u32,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            decisions: Decisions::default(),
            compare: Compare::default(),
            copy: CopyOpts::default(),
            keep_runs: KEEP_RUNS,
        }
    }
}

impl Options {
    pub fn is_default(&self) -> bool {
        *self == Options::default()
    }
}

/// A named set of [`Options`] that several jobs use: changing it changes
/// them all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedOptions {
    pub name: String,
    #[serde(default)]
    pub options: Options,
}

/// A folder that doesn't take every new file or folder that appears in it
/// (or in its subfolders without a rule of their own): only what was there
/// when the rule was made, and what is ticked by hand since.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NewItems {
    /// The folder, a full path inside one of the job's sources.
    pub folder: String,
    /// New files are taken.
    pub files: bool,
    /// New folders are taken.
    pub folders: bool,
    /// What is not new: paths relative to the folder, `/`-separated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known: Vec<String>,
}

/// Most items a folder can have recorded when it stops taking new ones.
pub const MAX_KNOWN: usize = 200_000;

/// The rule that decides for items inside `folder` (itself, or the nearest
/// folder above it with one): whether new files and new folders are taken.
pub fn new_items_state(rules: &[NewItems], folder: &str) -> (bool, bool, Option<String>) {
    rules
        .iter()
        .filter(|r| crate::selection::within(folder, &r.folder))
        .max_by_key(|r| crate::selection::norm(&r.folder).len())
        .map_or((true, true, None), |r| (r.files, r.folders, Some(r.folder.clone())))
}

/// An Ignore holding every rule in `rules` on `root`'s drive, for paths
/// relative to `root` (a drive root such as `C:\`).
fn rules_ignore(rules: &[NewItems], root: &str) -> btu_core::Ignore {
    let mut ig = btu_core::Ignore::new();
    for r in rules {
        if let Some(prefix) = crate::selection::rel_within(root, &r.folder) {
            ig.add_known(&prefix, r.files, r.folders, &r.known);
        }
    }
    ig
}

/// The drive (or share) root `p` is on, as `C:\`.
fn drive_root(p: &str) -> String {
    let p = crate::selection::norm(p);
    std::path::Path::new(&p)
        .ancestors()
        .last()
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or(p)
}

/// Everything inside `folder` that the rules take now (relative to it,
/// `/`-separated). An error past [`MAX_KNOWN`] items.
fn taken_now(rules: &[NewItems], folder: &str) -> Result<Vec<String>, String> {
    let root = drive_root(folder);
    let ig = rules_ignore(rules, &root);
    let base_rel = crate::selection::rel_within(&root, folder).unwrap_or_default();
    let mut out = Vec::new();
    let mut stack = vec![(std::path::PathBuf::from(folder), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let full_rel = if base_rel.is_empty() { r.clone() } else { format!("{base_rel}/{r}") };
            if ig.excluded(&full_rel, is_dir, 0) {
                continue;
            }
            if is_dir {
                stack.push((e.path(), r.clone()));
            }
            out.push(r);
            if out.len() > MAX_KNOWN {
                return Err(format!(
                    "{folder} holds more than {MAX_KNOWN} files and folders, too many to remember which are new"
                ));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Set whether `folder` takes new files and new folders. Everything the
/// job takes in it now stays taken. A rule that says the same as the one
/// above it is dropped.
pub fn set_new_items(rules: &mut Vec<NewItems>, folder: &str, files: bool, folders: bool) -> Result<(), String> {
    let folder = crate::selection::norm(folder);
    let others: Vec<NewItems> =
        rules.iter().filter(|r| !r.folder.eq_ignore_ascii_case(&folder)).cloned().collect();
    let (above_files, above_folders, _) = new_items_state(&others, &folder);
    // Nothing below this folder may say otherwise once it changes: the
    // rules inside it go too.
    let inner = |r: &NewItems| crate::selection::within(&r.folder, &folder);
    if (files, folders) == (above_files, above_folders) {
        rules.retain(|r| !inner(r));
        return Ok(());
    }
    let known = if files && folders { Vec::new() } else { taken_now(rules, &folder)? };
    rules.retain(|r| !inner(r));
    rules.push(NewItems { folder, files, folders, known });
    Ok(())
}

/// `path` was ticked by hand: it, the folders above it and (for a folder)
/// everything in it are no longer new to any rule above it.
pub fn know(rules: &mut [NewItems], path: &str) {
    let path = crate::selection::norm(path);
    let mut inside: Option<Vec<String>> = None;
    for r in rules.iter_mut() {
        let Some(rel) = crate::selection::rel_within(&r.folder, &path).filter(|x| !x.is_empty()) else {
            continue;
        };
        if r.files && r.folders {
            continue;
        }
        let mut add = Vec::new();
        let mut acc = String::new();
        for part in rel.split('/') {
            acc = if acc.is_empty() { part.to_string() } else { format!("{acc}/{part}") };
            add.push(acc.clone());
        }
        if std::path::Path::new(&path).is_dir() {
            let sub = inside.get_or_insert_with(|| taken_now(&[], &path).unwrap_or_default());
            add.extend(sub.iter().map(|s| format!("{rel}/{s}")));
        }
        for a in add {
            if !r.known.iter().any(|k| k.eq_ignore_ascii_case(&a)) {
                r.known.push(a);
            }
        }
    }
}

/// What a run did with the files, for the run history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    /// Files copied, replaced or deleted.
    #[serde(default)]
    pub changed: u64,
    #[serde(default)]
    pub unchanged: u64,
    /// Of the changed files that both sides had: told apart by their
    /// modified time only, and by their size.
    #[serde(default)]
    pub by_date: u64,
    #[serde(default)]
    pub by_size: u64,
    /// Files only the source had, and only the destination had.
    #[serde(default)]
    pub only_source: u64,
    #[serde(default)]
    pub only_dest: u64,
    #[serde(default)]
    pub deleted: u64,
    /// Bytes written.
    #[serde(default)]
    pub bytes: u64,
}

/// Where and by whom a run ran, for the run history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInfo {
    #[serde(default)]
    pub computer: String,
    #[serde(default)]
    pub user: String,
    /// The source as run (the first, for several-source jobs).
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub source_serial: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_free: Option<u64>,
    /// The destination as run (a drive named by serial or label, found).
    #[serde(default)]
    pub dest: String,
    #[serde(default)]
    pub dest_serial: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_free: Option<u64>,
}

fn yes() -> bool {
    true
}

fn five() -> u32 {
    5
}

fn keep_runs() -> u32 {
    KEEP_RUNS
}

fn is_true(b: &bool) -> bool {
    *b
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_five(n: &u32) -> bool {
    *n == 5
}

fn is_keep_runs(n: &u32) -> bool {
    *n == KEEP_RUNS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_stay_out_of_the_file() {
        assert_eq!(serde_json::to_string(&Options::default()).unwrap(), "{}");
        let o: Options = serde_json::from_str("{}").unwrap();
        assert_eq!(o, Options::default());
        let o: Options = serde_json::from_str(
            r#"{"decisions":{"only_dest":"copyback","differ":"newer"},"compare":{"content":true,"fat":false},"copy":{"retries":2},"keep_runs":5}"#,
        )
        .unwrap();
        assert_eq!(o.decisions.only_dest, OnlyDest::CopyBack);
        assert_eq!(o.decisions.differ, Differ::Newer);
        assert!(o.compare.content && !o.compare.fat);
        assert_eq!((o.copy.retries, o.copy.retry_wait, o.keep_runs), (2, 5, 5));
        let back: Options = serde_json::from_str(&serde_json::to_string(&o).unwrap()).unwrap();
        assert_eq!(back, o);
        assert_eq!(Differ::parse("IfNewer"), Some(Differ::IfNewer));
        assert!(OnlyDest::names().contains("copyback"));
    }

    #[test]
    fn what_a_mirror_and_an_update_delete() {
        let mut d = Decisions::default();
        assert!(d.deletes_extra(true) && !d.deletes_extra(false));
        assert!(d.deletes_empty_dirs(true) && !d.deletes_empty_dirs(false));
        d.only_dest = OnlyDest::Keep;
        assert!(!d.deletes_extra(true));
        d.empty_dest = EmptyDest::Delete;
        assert!(d.deletes_empty_dirs(false));
    }

    #[test]
    fn times_that_count_as_the_same() {
        const S: i64 = 1_000_000_000;
        let c = Compare::default();
        assert!(c.same_time(100 * S, 102 * S), "FAT: whole seconds, 2 s apart");
        assert!(!c.same_time(100 * S + 5, 101 * S + 5), "NTFS: exact");
        assert!(!c.same_time(100 * S, 100 * S + 3600 * S));
        let dst = Compare { ignore_dst: true, ..c };
        assert!(dst.same_time(100 * S + 7, 100 * S + 7 + 3600 * S));
        assert!(!dst.same_time(100 * S + 7, 100 * S + 8 + 3600 * S));
        let tol = Compare { tolerance_secs: 10, fat: false, ..c };
        assert!(tol.same_time(100 * S + 1, 109 * S));
        assert!(!tol.same_time(100 * S, 111 * S));
        let nofat = Compare { fat: false, ..c };
        assert!(!nofat.same_time(100 * S, 102 * S));
    }
}

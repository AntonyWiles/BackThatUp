//! Job definitions and their run history, stored as JSON.
//!
//! The config lives in `config.json` next to `btu.exe`, so the program is
//! portable and the GUI, the command line and the background agent/service
//! all see the same jobs. `BTU_CONFIG` (or `--config`) points somewhere else. Run history is kept
//! next to it in `state.json`, and sync bookkeeping in `sync\<job>.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use btu_core::{Compression, Ignore};
use btu_core::forget::Policy;
use serde::{Deserialize, Serialize};

use crate::options::{Counts, NewItems, Options, RunInfo, SharedOptions};
use crate::schedule::Schedule;
use crate::selection::Selection;

/// Default Windows exclusions applied to new partition jobs (all editable).
pub const PARTITION_DEFAULT_EXCLUDES: [&str; 5] = [
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "system volume information/",
    "$recycle.bin/",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Snapshots in a repository: every version kept, deduplicated.
    Versioned,
    /// Versions as plain dated folders in the destination, readable without
    /// the app; unchanged files are hard links to the previous version's.
    /// See [`crate::folders`].
    Folders,
    /// One-way: the destination folder becomes an exact copy of the source.
    Mirror,
    /// One-way, adding only: new and changed files are copied; nothing is
    /// deleted from the destination.
    Update,
    /// Two-way: changes on either side are carried to the other.
    Sync,
    /// A whole partition, read from a shadow copy, into one backup file
    /// (see `btu_core::archive`): a full backup, then incremental ones.
    Partition,
    /// Git repositories: the bare repos in a git server folder and every
    /// GitHub repo the GitHub CLI's user owns, each as a zip of its latest
    /// commit and a bundle of its whole history, in a dated folder per run
    /// (see `btu_git`). Sources: the folder and/or [`btu_git::GITHUB`].
    Git,
}

impl Kind {
    pub const ALL: [Kind; 7] = [
        Kind::Versioned,
        Kind::Folders,
        Kind::Mirror,
        Kind::Update,
        Kind::Sync,
        Kind::Partition,
        Kind::Git,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Versioned => "versioned",
            Kind::Folders => "folders",
            Kind::Mirror => "mirror",
            Kind::Update => "update",
            Kind::Sync => "sync",
            Kind::Partition => "partition",
            Kind::Git => "git",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "versioned" => Kind::Versioned,
            "folders" => Kind::Folders,
            "mirror" => Kind::Mirror,
            "update" => Kind::Update,
            "sync" => Kind::Sync,
            "partition" => Kind::Partition,
            "git" => Kind::Git,
            _ => return None,
        })
    }

    /// Mirror, update, sync and partition don't take a list of folders
    /// (mirror, update and sync have one; partition has partitions and
    /// disks).
    pub fn one_source(self) -> bool {
        matches!(self, Kind::Mirror | Kind::Update | Kind::Sync | Kind::Partition)
    }

    /// Versioned, folders and partition keep old versions, so retention applies.
    pub fn keeps_versions(self) -> bool {
        matches!(self, Kind::Versioned | Kind::Folders | Kind::Partition)
    }

    /// Versioned stores snapshots in a BTU repository folder.
    pub fn uses_repo(self) -> bool {
        matches!(self, Kind::Versioned)
    }

    /// Versioned and partition backups are compressed and can be checked
    /// after each run (quick and full checks).
    pub fn checked(self) -> bool {
        matches!(self, Kind::Versioned | Kind::Partition)
    }
}

/// Sync only: what happens when a file changed on both sides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Conflict {
    /// The newer file wins; the other is kept next to it, renamed
    /// `name (conflict <time> <side>).ext`.
    #[default]
    KeepBoth,
    /// The newer file wins; the older one goes to `.btu-deleted` (when
    /// deleted files are kept) or is overwritten.
    Newer,
    /// The source's (A's) file wins, whichever is newer.
    Source,
    /// The destination's (B's) file wins.
    #[serde(rename = "destination")]
    Dest,
    /// Both are left as they are; the run names the file.
    Skip,
}

impl Conflict {
    pub const ALL: [Conflict; 5] =
        [Conflict::KeepBoth, Conflict::Newer, Conflict::Source, Conflict::Dest, Conflict::Skip];

    pub fn as_str(self) -> &'static str {
        match self {
            Conflict::KeepBoth => "keepboth",
            Conflict::Newer => "newer",
            Conflict::Source => "source",
            Conflict::Dest => "destination",
            Conflict::Skip => "skip",
        }
    }

    pub fn parse(s: &str) -> Option<Conflict> {
        Some(match s {
            "keepboth" => Conflict::KeepBoth,
            "newer" => Conflict::Newer,
            "source" => Conflict::Source,
            "destination" | "dest" => Conflict::Dest,
            "skip" => Conflict::Skip,
            _ => return None,
        })
    }

    /// What it does, in words.
    pub fn words(self) -> &'static str {
        match self {
            Conflict::KeepBoth => "the newer one wins and the other is kept beside it, renamed",
            Conflict::Newer => "the newer one wins",
            Conflict::Source => "the source's file wins",
            Conflict::Dest => "the destination's file wins",
            Conflict::Skip => "both are left as they are",
        }
    }

    fn is_default(&self) -> bool {
        *self == Conflict::KeepBoth
    }
}

/// Whether a versioned job reads its sources from a Volume Shadow Copy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vss {
    /// Use a shadow copy when one can be made (running as administrator, on
    /// an NTFS or ReFS drive); otherwise read the live files and say so.
    #[default]
    Auto,
    /// Always read the live files.
    Off,
    /// Fail the run if no shadow copy can be made.
    Require,
}

impl Vss {
    pub fn as_str(self) -> &'static str {
        match self {
            Vss::Auto => "auto",
            Vss::Off => "off",
            Vss::Require => "require",
        }
    }

    pub fn parse(s: &str) -> Option<Vss> {
        Some(match s {
            "auto" => Vss::Auto,
            "off" => Vss::Off,
            "require" => Vss::Require,
            _ => return None,
        })
    }

    fn is_auto(&self) -> bool {
        *self == Vss::Auto
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    #[serde(default)]
    pub last: u32,
    #[serde(default)]
    pub hourly: u32,
    #[serde(default)]
    pub daily: u32,
    #[serde(default)]
    pub weekly: u32,
    #[serde(default)]
    pub monthly: u32,
    #[serde(default)]
    pub yearly: u32,
}

impl Retention {
    pub fn policy(&self) -> Policy {
        Policy {
            last: self.last,
            hourly: self.hourly,
            daily: self.daily,
            weekly: self.weekly,
            monthly: self.monthly,
            yearly: self.yearly,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.policy().is_empty()
    }
}

/// One folder a run walks; see [`Job::run_roots`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRoot {
    pub folder: String,
    /// The names to take from it; empty: all of it.
    pub only: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    pub kind: Kind,
    /// Folders to protect. Mirror and sync use exactly one.
    pub sources: Vec<String>,
    /// Repository (versioned) or folder (mirror, sync).
    pub destination: String,
    /// Files and folders inside the sources that are left out (full paths,
    /// unticked in the file tree). See [`crate::selection`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
    /// File types (extensions, without the dot) that are left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_types: Vec<String>,
    /// Ignore rules (see `btu_core::ignore`), for patterns that the tree
    /// can't express, such as `node_modules/` anywhere.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<u64>,
    #[serde(default)]
    pub schedule: Schedule,
    /// Run soon after files in the sources change.
    #[serde(default)]
    pub watch: bool,
    /// Versioned and folders: which versions to keep after each run.
    #[serde(default, skip_serializing_if = "Retention::is_empty")]
    pub retention: Retention,
    /// Mirror, update and sync: move files deleted or overwritten in the
    /// destination into `.btu-deleted\<time>\` instead of removing them.
    #[serde(default = "yes")]
    pub keep_deleted: bool,
    /// Mirror, update and sync: after each run, remove `.btu-deleted\<time>`
    /// folders older than this many days. 0: keep them forever.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub undo_days: u32,
    /// Sync only: what to do with a file changed on both sides.
    #[serde(default, skip_serializing_if = "Conflict::is_default")]
    pub conflict: Conflict,
    /// Mirror, update and folders: re-read every file after copying it and
    /// compare it with the source; a difference is an error for that file.
    #[serde(default, skip_serializing_if = "is_false")]
    pub check_copies: bool,
    /// Versioned only: test-restore this many random files after each run.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub test_restore: u32,
    /// Versioned and partition: when the backup is done, read the backed-up
    /// data back and compare it with the source (partition: the same shadow
    /// copy, every block; versioned: every file).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub compare_source: bool,
    /// Versioned only: after each run, check that every chunk the
    /// snapshots need is in the repository (quick; nothing is re-read).
    #[serde(default, skip_serializing_if = "is_false")]
    pub verify: bool,
    /// Versioned only: after a run, re-read and re-hash everything stored
    /// once the last full check is at least this many days old. 0: never.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub full_verify_days: u32,
    /// Versioned and partition: compression level for new data in the
    /// repository (`None` uses the repository default, `balanced`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<Compression>,
    /// Partition only: make a full backup every this many backups (the
    /// rest are incremental). 0: only the first is full.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub full_every: u32,
    /// Partition only: read every sector instead of skipping unallocated
    /// free space via the volume bitmap.
    #[serde(default, skip_serializing_if = "is_false")]
    pub image_all_sectors: bool,
    /// Partition only: each backup in its own file, written once and
    /// never changed (old ones are deleted a full backup and the
    /// incrementals after it at a time). Off: all in one file.
    #[serde(default, skip_serializing_if = "is_false")]
    pub split_files: bool,
    /// Partition only, with `split_files`: cut each backup's file into
    /// pieces of at most this many MiB, to move or copy them more easily.
    /// 0: one piece.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub piece_mb: u32,
    /// Versioned and partition: read the sources from a shadow copy.
    /// Always `Vss::Require` for partition jobs.
    #[serde(default, skip_serializing_if = "Vss::is_auto")]
    pub vss: Vss,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Run a missed scheduled run (the PC was off or asleep) as soon as the
    /// PC is back on. Off: a run more than a few minutes late is skipped.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub catch_up: bool,
    /// Don't start scheduled or watched runs while the PC runs on battery;
    /// they run once it is plugged in.
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_on_battery: bool,
    /// Also leave out what the shared skip list ([`Config::skip`]) names.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub shared_skip: bool,
    /// Sources in virtual disks: ask Hyper-V to have the VMs flush their
    /// writes for the shadow copy (only VMs it can copy without pausing).
    #[serde(default, skip_serializing_if = "is_false")]
    pub hyperv: bool,
    /// Git only: also copy the git server folder's `loose-backups` folder.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub git_loose: bool,
    /// Decisions, compare, copy and history options (mirror, update and
    /// sync use the first three), unless the job uses a shared set.
    #[serde(default, skip_serializing_if = "Options::is_default")]
    pub options: Options,
    /// The name of the shared options ([`Config::shared`]) the job uses
    /// in place of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_options: Option<String>,
    /// Folders that don't take every new file or folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_items: Vec<NewItems>,
}

fn yes() -> bool {
    true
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

/// Where a partition job's backups go: `<destination>\<job name>.btu`, or
/// the destination itself if it names a `.btu` file.
pub fn backup_file_for(job_name: &str, destination: &str) -> PathBuf {
    let dest = Path::new(destination);
    let ext = btu_core::archive::EXTENSION;
    if dest.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
        return dest.to_path_buf();
    }
    let mut name: String = job_name
        .chars()
        .map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c })
        .collect();
    name = name.trim().trim_end_matches('.').to_string();
    if name.is_empty() {
        name = "backup".into();
    }
    dest.join(format!("{name}.{ext}"))
}

impl Job {
    /// Partition only: the one file its backups go in (see
    /// [`backup_file_for`]).
    pub fn backup_file(&self) -> PathBuf {
        backup_file_for(&self.name, &crate::volume::resolve_or_raw(&self.destination))
    }

    /// Partition only: open its backups to add one, in the layout it uses.
    pub fn open_for_backup(&self) -> btu_core::Result<btu_core::archive::Archive> {
        let path = self.backup_file();
        if self.split_files {
            btu_core::archive::Archive::open_for_split_backup(&path, u64::from(self.piece_mb) << 20)
        } else {
            btu_core::archive::Archive::open_for_backup(&path)
        }
    }

    /// The rules every source shares: `exclude`, file types and size limit.
    pub fn ignore(&self) -> btu_core::Result<Ignore> {
        let mut ig = Ignore::new();
        for p in &self.exclude {
            ig.add(p)?;
        }
        for t in &self.skip_types {
            ig.add_type(t)?;
        }
        ig.max_size = self.max_size;
        Ok(ig)
    }

    /// [`Job::ignore`] plus the skipped paths inside `source`, and its
    /// folders that take no new items.
    pub fn ignore_for(&self, source: &str) -> btu_core::Result<Ignore> {
        let mut ig = self.ignore()?;
        for r in self.selection().rules_for(source) {
            ig.add(&r)?;
        }
        for n in &self.new_items {
            if let Some(prefix) = crate::selection::rel_within(source, &n.folder) {
                ig.add_known(&prefix, n.files, n.folders, &n.known);
            }
        }
        Ok(ig)
    }

    /// The options the job runs with: the shared set it names (if it is
    /// still there), else its own.
    pub fn options_in(&self, cfg: &Config) -> Options {
        self.shared_options
            .as_deref()
            .and_then(|n| cfg.shared.iter().find(|s| s.name == n))
            .map_or(self.options, |s| s.options)
    }

    /// The job with its destination's `%SERIAL=…%` or `%LABEL=…%` swapped
    /// for the drive that has it now (see [`crate::volume`]).
    pub fn resolved(&self) -> Result<Job, String> {
        if !crate::volume::is_named(&self.destination) {
            return Ok(self.clone());
        }
        let mut j = self.clone();
        j.destination = crate::volume::resolve(&self.destination)?;
        Ok(j)
    }

    /// [`Job::resolved`], or the job as it is when the drive isn't there.
    pub fn resolved_or_same(&self) -> Job {
        self.resolved().unwrap_or_else(|_| self.clone())
    }

    /// The destination as a path: with a named drive, where it is now (or
    /// as written, if it isn't plugged in).
    pub fn dest_path(&self) -> PathBuf {
        PathBuf::from(crate::volume::resolve_or_raw(&self.destination))
    }

    /// [`Job::ignore_for`] plus, if the job uses it, the shared skip list:
    /// its file types and rules, its paths inside `source`, and the smaller
    /// of the two size limits.
    pub fn ignore_with(&self, source: &str, shared: &SkipList) -> btu_core::Result<Ignore> {
        let mut ig = self.ignore_for(source)?;
        if self.shared_skip {
            shared.add_to(&mut ig, source)?;
        }
        Ok(ig)
    }

    /// What a run walks: each folder source as it is, and files picked one
    /// by one as their folder with only those names taken (files in one
    /// folder go together). `is_file` says which sources are files.
    pub fn run_roots(&self, is_file: &dyn Fn(&str) -> bool) -> Vec<RunRoot> {
        let mut out: Vec<RunRoot> = Vec::new();
        for s in &self.sources {
            let p = Path::new(s);
            let parent = p.parent().filter(|_| is_file(s));
            let (Some(parent), Some(name)) = (parent, p.file_name()) else {
                out.push(RunRoot { folder: s.clone(), only: Vec::new() });
                continue;
            };
            let folder = parent.to_string_lossy().into_owned();
            let name = name.to_string_lossy().into_owned();
            match out.iter_mut().find(|r| !r.only.is_empty() && r.folder.eq_ignore_ascii_case(&folder)) {
                Some(r) => r.only.push(name),
                None => out.push(RunRoot { folder, only: vec![name] }),
            }
        }
        out
    }

    /// [`Job::ignore_with`] for one [`RunRoot`].
    pub fn ignore_run(&self, root: &RunRoot, shared: &SkipList) -> btu_core::Result<Ignore> {
        let mut ig = self.ignore_with(&root.folder, shared)?;
        if !root.only.is_empty() {
            ig.only(&root.only);
        }
        Ok(ig)
    }

    /// Git only: what a run backs up. `force` copies every repo, changed
    /// or not.
    pub fn git_plan(&self, force: bool) -> btu_git::Plan {
        btu_git::Plan {
            server: self.sources.iter().find(|s| !btu_git::is_github(s)).map(PathBuf::from),
            github: self.sources.iter().any(|s| btu_git::is_github(s)),
            loose: self.git_loose,
            force,
            only: Vec::new(),
        }
    }

    pub fn selection(&self) -> Selection {
        Selection::new(&self.sources, &self.skip)
    }

    /// Check the job makes sense before it is saved or run. A destination
    /// on a drive named by serial or label is checked on the drive that has
    /// it now; when none does, only what doesn't need the drive is checked.
    pub fn validate(&self) -> Result<(), String> {
        if let Some((_, rest)) = crate::volume::parse(&self.destination) {
            let mut j = self.clone();
            j.destination = match crate::volume::resolve(&self.destination) {
                Ok(p) => p,
                // A stand-in no source can overlap.
                Err(_) => format!(r"\\btu-drive-not-plugged-in\x\{rest}"),
            };
            return j.validate();
        }
        for n in &self.new_items {
            if !self.sources.iter().any(|s| crate::selection::within(&n.folder, s)) {
                return Err(format!("{}: new-item rule for a folder outside the job's sources", n.folder));
            }
        }
        if let Some(n) = &self.shared_options
            && n.trim().is_empty()
        {
            return Err("the shared options need a name".into());
        }
        if self.name.trim().is_empty() {
            return Err("a job needs a name".into());
        }
        // Plain-folder versions carry the job's name in their folder name.
        if self
            .name
            .contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
            || self.name.chars().any(char::is_control)
        {
            return Err("job names can't contain \\ / : * ? \" < > |".into());
        }
        if self.kind == Kind::Git {
            return self.validate_git();
        }
        if self.sources.is_empty() {
            return Err(if self.kind == Kind::Partition {
                "a partition job needs a partition to back up".into()
            } else {
                "a job needs at least one source folder".into()
            });
        }
        if self.kind.one_source() && self.kind != Kind::Partition && self.sources.len() != 1 {
            return Err(format!("a {} job has exactly one source folder", self.kind.as_str()));
        }
        if self.destination.trim().is_empty() {
            return Err("a job needs a destination".into());
        }
        if self.piece_mb > 0 && u64::from(self.piece_mb) << 20 < btu_core::split::MIN_PIECE {
            return Err(format!("pieces must be at least {} MB", btu_core::split::MIN_PIECE >> 20));
        }
        let virt: Vec<crate::vdisk::VPath> = self.sources.iter().filter_map(|s| crate::vdisk::split(s)).collect();
        if !virt.is_empty() {
            if self.kind == Kind::Sync {
                return Err("a sync job can't write into a virtual disk; use a mirror or update job".into());
            }
            if self.watch {
                return Err("changes inside a virtual disk can't be watched; run it on a schedule".into());
            }
            for v in &virt {
                if self.kind != Kind::Partition && v.part.is_none() {
                    return Err(format!("{}: pick a partition of the disk, or folders in one", v.file));
                }
                if self.kind == Kind::Partition && !v.inner.is_empty() {
                    return Err(format!("{}: a partition job backs up whole partitions, not folders", v.part_source()));
                }
                if crate::fsutil::inside(Path::new(&self.destination), Path::new(&v.file)) {
                    return Err(format!("the destination {} is inside the disk file {}", self.destination, v.file));
                }
            }
        }
        // Several-source jobs read a picked file from its folder (see
        // `run_roots`); mirror, update and sync copy one folder.
        if self.kind.one_source()
            && self.kind != Kind::Partition
            && let Some(f) = self.sources.iter().find(|s| !crate::vdisk::is_virtual(s) && Path::new(s).is_file())
        {
            return Err(format!("{f} is a file; back up the folder it is in, leaving out the rest"));
        }
        if self.kind == Kind::Partition {
            for s in &self.sources {
                if btu_scan::partitions::normalize_root(s).is_none()
                    && btu_scan::partitions::parse_disk_source(s).is_none()
                    && !crate::vdisk::is_virtual(s)
                {
                    return Err(format!("{s} is not a partition root or disk (pick a drive such as C:\\)"));
                }
            }
            if self.vss != Vss::Require {
                return Err("a partition backup requires Volume Shadow Copy (VSS)".into());
            }
            if self.watch {
                return Err(
                    "partition backups run on a schedule or manually, not on every file change"
                        .into(),
                );
            }
        }
        for s in &self.sources {
            self.ignore_for(s).map_err(|e| e.to_string())?;
            if let Some(o) = self
                .sources
                .iter()
                .find(|o| *o != s && crate::selection::within(s, o))
            {
                return Err(format!("the source {s} is inside the source {o}"));
            }
        }
        if self.kind == Kind::Partition {
            let dst = Path::new(&self.destination);
            for s in self
                .sources
                .iter()
                .filter(|s| btu_scan::partitions::parse_disk_source(s).is_none() && !crate::vdisk::is_virtual(s))
            {
                let src = Path::new(s);
                if crate::fsutil::inside(dst, src) || crate::fsutil::inside(src, dst) {
                    return Err(format!(
                        "the destination {} is on the same partition as {s}; choose a folder on another drive",
                        self.destination
                    ));
                }
            }
            // A whole disk: the destination must not be on it.
            for id in self.sources.iter().filter_map(|s| btu_scan::partitions::parse_disk_source(s)) {
                let on = btu_scan::partitions::normalize_root(self.destination.get(..3).unwrap_or(""))
                    .and_then(|r| btu_scan::partitions::inspect(&r))
                    .and_then(|p| p.disk_number);
                if on.is_some() && on == btu_scan::partitions::find_disk(id) {
                    return Err(format!(
                        "the destination {} is on the disk this job backs up; choose a folder on another disk",
                        self.destination
                    ));
                }
            }
        } else if self.kind.one_source() && !crate::vdisk::is_virtual(&self.sources[0]) {
            crate::fsutil::check_pair(Path::new(&self.sources[0]), Path::new(&self.destination))?;
        } else {
            for s in &self.sources {
                if crate::fsutil::inside(Path::new(&self.destination), Path::new(s)) {
                    return Err(format!(
                        "the destination {} is inside the source {s}; it would back itself up",
                        self.destination
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_git(&self) -> Result<(), String> {
        let folders: Vec<&String> = self.sources.iter().filter(|s| !btu_git::is_github(s)).collect();
        if self.sources.is_empty() {
            return Err("a git job needs a git server folder, GitHub, or both".into());
        }
        if folders.len() > 1 {
            return Err("a git job backs up one git server folder".into());
        }
        if self.sources.iter().filter(|s| btu_git::is_github(s)).count() > 1 {
            return Err(format!("{} is listed twice", btu_git::GITHUB));
        }
        if let Some(f) = folders.iter().find(|f| f.trim().is_empty() || crate::vdisk::is_virtual(f)) {
            return Err(format!("'{f}' is not a folder on this PC"));
        }
        if self.destination.trim().is_empty() {
            return Err("a job needs a destination".into());
        }
        if self.watch {
            return Err("git backups run on a schedule or manually, not on every file change".into());
        }
        for f in folders {
            if crate::fsutil::inside(Path::new(&self.destination), Path::new(f)) {
                return Err(format!("the destination {} is inside the git server folder {f}", self.destination));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub jobs: Vec<Job>,
    /// What every job leaves out (unless it turns `shared_skip` off).
    #[serde(default, skip_serializing_if = "SkipList::is_empty")]
    pub skip: SkipList,
    /// Named sets of options jobs can share (see [`Job::shared_options`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<SharedOptions>,
}

impl Config {
    /// Refuse `job` (replacing the job named `replacing`, if any) when its
    /// destination would mix with another job's: the same folder, or one
    /// inside the other. Allowed: plain-folder jobs, whose versions carry
    /// the job's name, in the same folder or inside one another; repository
    /// jobs sharing a repository, whose snapshots record their source,
    /// unless both back up the same folder; and anything next to or inside
    /// a partition job's folder, which holds only its backup file.
    pub fn check_destination(&self, job: &Job, replacing: Option<&str>) -> Result<(), String> {
        let job = &job.resolved_or_same();
        let d = Path::new(&job.destination);
        for o in &self.jobs {
            if Some(o.name.as_str()) == replacing || o.name == job.name {
                continue;
            }
            let o = &o.resolved_or_same();
            let od = Path::new(&o.destination);
            // A partition job touches only its backup file; it clashes only
            // with that file, or with a job that owns the folder it sits in.
            if job.kind == Kind::Partition || o.kind == Kind::Partition {
                let (p, other) = if job.kind == Kind::Partition { (job, o) } else { (o, job) };
                let file = p.backup_file();
                if other.kind == Kind::Partition {
                    if crate::fsutil::same(&file, &other.backup_file()) {
                        return Err(format!(
                            "job '{}' already writes {}",
                            o.name,
                            file.display()
                        ));
                    }
                } else if other.kind != Kind::Folders
                    && crate::fsutil::inside(&file, Path::new(&other.destination))
                {
                    return Err(format!(
                        "the backup file {} is inside job '{}'s destination {}",
                        file.display(),
                        other.name,
                        other.destination
                    ));
                }
                continue;
            }
            if crate::fsutil::same(d, od) {
                if job.kind == Kind::Folders && o.kind == Kind::Folders {
                    continue;
                }
                if job.kind.uses_repo() && o.kind.uses_repo() {
                    // Snapshots are grouped by source for retention.
                    let key = |j: &Job, s: &str| match j.kind {
                        Kind::Partition => btu_scan::partitions::normalize_root(s)
                            .unwrap_or_else(|| s.to_string()),
                        _ => s.to_string(),
                    };
                    if let Some(s) = job.sources.iter().find(|s| {
                        o.sources.iter().any(|x| {
                            crate::fsutil::same(Path::new(&key(job, s)), Path::new(&key(o, x)))
                        })
                    }) {
                        return Err(format!(
                            "job '{}' already backs up {s} into {}",
                            o.name, o.destination
                        ));
                    }
                    continue;
                }
                return Err(format!("{} is job '{}'s destination", job.destination, o.name));
            }
            if crate::fsutil::inside(d, od) && o.kind != Kind::Folders {
                return Err(format!(
                    "{} is inside job '{}'s destination {}",
                    job.destination, o.name, o.destination
                ));
            }
            if crate::fsutil::inside(od, d) && job.kind != Kind::Folders {
                return Err(format!(
                    "job '{}'s destination {} is inside {}",
                    o.name, o.destination, job.destination
                ));
            }
        }
        Ok(())
    }
}

/// The shared skip list: file types, rules, paths and a size limit that
/// apply to every job that uses it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkipList {
    /// File types: extensions, lowercase, without the dot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<String>,
    /// Ignore rules, the same as [`Job::exclude`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Full paths of folders and files; each applies to the job sources
    /// that contain it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<u64>,
}

impl SkipList {
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
            && self.exclude.is_empty()
            && self.paths.is_empty()
            && self.max_size.is_none()
    }

    /// Check the rules and types can be read.
    pub fn validate(&self) -> Result<(), String> {
        self.add_to(&mut Ignore::new(), "")
            .map_err(|e| e.to_string())
    }

    /// Add the list to `ig`, for the backup source `source`: the paths
    /// inside it become rules anchored to it, as a job's own skips do.
    pub fn add_to(&self, ig: &mut Ignore, source: &str) -> btu_core::Result<()> {
        for t in &self.types {
            ig.add_type(t)?;
        }
        for r in &self.exclude {
            ig.add(r)?;
        }
        if !source.is_empty() {
            let sources = [source.to_string()];
            for r in Selection::new(&sources, &self.paths).rules_for(source) {
                ig.add(&r)?;
            }
        }
        ig.max_size = match (ig.max_size, self.max_size) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Ok(())
    }
}

/// What happened the last time a job ran.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Unix seconds.
    pub started: u64,
    pub finished: u64,
    pub ok: bool,
    /// One-line summary or the error.
    pub summary: String,
    /// Notices that don't mean missing data, such as falling back to reading
    /// files live when no shadow copy could be made. (Records written before
    /// `unreadable` existed counted unreadable files here too.)
    #[serde(default)]
    pub warnings: u64,
    /// Files or folders that could not be read or copied. The run still
    /// counts as ok, but they are missing from the backup.
    #[serde(default)]
    pub unreadable: u64,
    /// The job's sources when it ran, so a folder added to the job since
    /// isn't taken for backed up. Empty in records from before this existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// The type of job it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    /// What it did with the files (jobs that count them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<Counts>,
    /// Where it ran, and the drives it used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<RunInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub last: BTreeMap<String, RunRecord>,
    /// Last run that succeeded, per job: the "last backup" date.
    #[serde(default)]
    pub last_ok: BTreeMap<String, RunRecord>,
    /// When each job's repository last passed a full verify (Unix seconds).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_full_verify: BTreeMap<String, u64>,
    /// The latest check of each kind on each job's destination.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub checks: BTreeMap<String, Checks>,
    /// Jobs whose backups are gone from their destination: it answers, but
    /// nothing the job wrote is there any more. Never saved; the app fills
    /// it in from its looks at the destinations.
    #[serde(skip)]
    pub missing: std::collections::BTreeSet<String>,
}

impl State {
    /// `job`'s latest checks. A full check from before each check was kept
    /// shows from the time of the last full verify.
    pub fn checks_of(&self, job: &str) -> Checks {
        let mut c = self.checks.get(job).cloned().unwrap_or_default();
        if c.full.is_none()
            && let Some(&t) = self.last_full_verify.get(job)
        {
            c.full = Some(CheckRecord { time: t, ok: true, summary: String::new() });
        }
        if c.source.is_none()
            && let Some(r) = self.last_ok.get(job)
            && r.summary.contains("verified against the source")
        {
            c.source = Some(CheckRecord { time: r.finished, ok: true, summary: String::new() });
        }
        c
    }
}

/// One check of a job's destination.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    /// Unix seconds, when it finished.
    pub time: u64,
    pub ok: bool,
    pub summary: String,
}

/// The latest check of each kind on one job's destination.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checks {
    /// Everything the backups need is there and readable (no data re-read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick: Option<CheckRecord>,
    /// Every stored byte re-read and checked against its hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full: Option<CheckRecord>,
    /// The newest backup read back and compared with the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<CheckRecord>,
}

/// Which kind of check, for [`Store::record_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    Quick,
    Full,
    Source,
}

/// Where the config, state and sync files live.
#[derive(Debug, Clone)]
pub struct Store {
    pub config_path: PathBuf,
}

impl Store {
    /// `BTU_CONFIG`, else `config.json` next to the program, so the program
    /// and its settings travel together.
    pub fn default_path() -> PathBuf {
        if let Some(p) = std::env::var_os("BTU_CONFIG") {
            return PathBuf::from(p);
        }
        Store::exe_dir().join("config.json")
    }

    /// The folder this program's file is in (the working folder if that
    /// can't be found).
    pub fn exe_dir() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf))
            .unwrap_or_default()
    }

    /// Where versions before the move to the program's folder kept their
    /// settings.
    pub fn old_dir() -> PathBuf {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("BackThatUp")
    }

    /// Bring the settings an older version left in `old` over to this
    /// store's folder, once: only when this folder has no job file yet and
    /// `old` has one. Files are copied, then the copied ones removed from
    /// `old`; anything that fails to copy is left where it was. Returns what
    /// happened, for the log, or None when there was nothing to do.
    pub fn take_over_from(&self, old: &Path) -> Option<String> {
        let dir = self.dir();
        if self.config_path.exists() || !old.join("config.json").is_file() {
            return None;
        }
        if same_dir(old, &dir) {
            return None;
        }
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Some(format!("could not bring settings over from {}: {}: {e}", old.display(), dir.display()));
        }
        let mut moved = Vec::new();
        let mut failed = Vec::new();
        for name in ["config.json", "state.json", "settings.json", "commander.json", "sync", "runs", "logs"] {
            let from = old.join(name);
            if !from.exists() {
                continue;
            }
            let to = dir.join(name);
            match copy_all(&from, &to) {
                Ok(()) => {
                    let _ = if from.is_dir() { std::fs::remove_dir_all(&from) } else { std::fs::remove_file(&from) };
                    moved.push(name);
                }
                Err(e) => failed.push(format!("{name}: {e}")),
            }
        }
        // The rest (lock, mounts, api.json) only matters while a program
        // runs: tidy it away, and the folder if that leaves it empty. Folders
        // only go when empty, so nothing in use is lost.
        if failed.is_empty() {
            let _ = std::fs::remove_file(old.join("scheduler.lock"));
            let _ = std::fs::remove_file(old.join("api.json"));
            let _ = std::fs::remove_dir(old.join("mounts"));
            let _ = std::fs::remove_dir(old);
        }
        let mut msg = format!("settings brought over from {} to {}: {}", old.display(), dir.display(), moved.join(", "));
        if !failed.is_empty() {
            msg.push_str(&format!("; left behind: {}", failed.join("; ")));
        }
        Some(msg)
    }

    pub fn new(config_path: Option<PathBuf>) -> Store {
        Store {
            config_path: config_path.unwrap_or_else(Store::default_path),
        }
    }

    pub fn dir(&self) -> PathBuf {
        self.config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    pub fn state_path(&self) -> PathBuf {
        self.dir().join("state.json")
    }

    pub fn sync_state_path(&self, job: &str) -> PathBuf {
        self.dir().join("sync").join(format!("{job}.json"))
    }

    pub fn load(&self) -> Result<Config, String> {
        read_json(&self.config_path).map(Option::unwrap_or_default)
    }

    pub fn save(&self, cfg: &Config) -> Result<(), String> {
        write_json(&self.config_path, cfg)
    }

    pub fn load_state(&self) -> State {
        read_json(&self.state_path())
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub fn record(&self, job: &str, rec: RunRecord) -> Result<(), String> {
        let keep = self
            .load()
            .ok()
            .and_then(|cfg| cfg.jobs.iter().find(|j| j.name == job).map(|j| j.options_in(&cfg).keep_runs))
            .unwrap_or(crate::options::KEEP_RUNS);
        let history = self.add_run(job, &rec, keep as usize);
        let mut st = self.load_state();
        if rec.ok {
            st.last_ok.insert(job.to_string(), rec.clone());
        }
        st.last.insert(job.to_string(), rec);
        write_json(&self.state_path(), &st)?;
        history
    }

    /// Where `job`'s run history is kept.
    pub fn runs_path(&self, job: &str) -> PathBuf {
        self.dir().join("runs").join(format!("{job}.json"))
    }

    /// `job`'s runs, newest first.
    pub fn runs(&self, job: &str) -> Vec<RunRecord> {
        read_json(&self.runs_path(job)).ok().flatten().unwrap_or_default()
    }

    /// Put `rec` first in `job`'s history, keeping at most `keep` runs.
    fn add_run(&self, job: &str, rec: &RunRecord, keep: usize) -> Result<(), String> {
        let mut runs = self.runs(job);
        runs.insert(0, rec.clone());
        self.keep_runs(job, &mut runs, keep)
    }

    /// Cut `job`'s history to its newest `keep` runs (none: the file goes).
    pub fn trim_runs(&self, job: &str, keep: usize) -> Result<(), String> {
        let mut runs = self.runs(job);
        self.keep_runs(job, &mut runs, keep)
    }

    fn keep_runs(&self, job: &str, runs: &mut Vec<RunRecord>, keep: usize) -> Result<(), String> {
        runs.truncate(keep);
        let path = self.runs_path(job);
        if runs.is_empty() {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", path.display())),
                _ => Ok(()),
            };
        }
        write_json(&path, runs)
    }

    /// A job was renamed: its run history and last runs follow it.
    pub fn rename_runs(&self, old: &str, new: &str) -> Result<(), String> {
        if old == new {
            return Ok(());
        }
        let from = self.runs_path(old);
        if from.exists() {
            let to = self.runs_path(new);
            let _ = fs::remove_file(&to);
            fs::rename(&from, &to).map_err(|e| format!("{}: {e}", from.display()))?;
        }
        let mut st = self.load_state();
        let mut changed = false;
        for map in [&mut st.last, &mut st.last_ok] {
            if let Some(r) = map.remove(old) {
                map.insert(new.to_string(), r);
                changed = true;
            }
        }
        if let Some(c) = st.checks.remove(old) {
            st.checks.insert(new.to_string(), c);
            changed = true;
        }
        if let Some(t) = st.last_full_verify.remove(old) {
            st.last_full_verify.insert(new.to_string(), t);
            changed = true;
        }
        if changed { write_json(&self.state_path(), &st) } else { Ok(()) }
    }

    /// Keep the outcome of a check of `job`'s destination. A full check that
    /// passed also counts as the last full verify.
    pub fn record_check(&self, job: &str, kind: CheckKind, ok: bool, summary: &str) -> Result<(), String> {
        let mut st = self.load_state();
        let rec = CheckRecord {
            time: crate::runner::now(),
            ok,
            summary: summary.to_string(),
        };
        if kind == CheckKind::Full && ok {
            st.last_full_verify.insert(job.to_string(), rec.time);
        }
        let c = st.checks.entry(job.to_string()).or_default();
        match kind {
            CheckKind::Quick => c.quick = Some(rec),
            CheckKind::Full => c.full = Some(rec),
            CheckKind::Source => c.source = Some(rec),
        }
        write_json(&self.state_path(), &st)
    }

    /// Note that `job`'s repository passed a full verify at `when`.
    pub fn record_full_verify(&self, job: &str, when: u64) -> Result<(), String> {
        let mut st = self.load_state();
        st.last_full_verify.insert(job.to_string(), when);
        write_json(&self.state_path(), &st)
    }
}

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Whether two folders are the same one (compared fully resolved when they
/// both exist).
fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Copy a file, or a folder and everything in it.
fn copy_all(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for e in fs::read_dir(from)? {
            let e = e?;
            copy_all(&e.path(), &to.join(e.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(from, to).map(|_| ())
    }
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let json = serde_json::to_vec_pretty(value).expect("serializes");
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, json).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_json(extra: &str) -> String {
        format!(
            r#"{{"name":"a","kind":"versioned","sources":["C:\\a"],"destination":"D:\\r"{extra}}}"#
        )
    }

    #[test]
    fn new_fields_default_and_stay_out_of_the_file() {
        let j: Job = serde_json::from_str(&job_json("")).unwrap();
        assert!(j.catch_up && j.shared_skip && !j.skip_on_battery);
        let out = serde_json::to_string(&j).unwrap();
        for k in ["catch_up", "skip_on_battery", "shared_skip"] {
            assert!(!out.contains(k), "{out}");
        }
        let j: Job = serde_json::from_str(&job_json(
            r#","catch_up":false,"skip_on_battery":true,"shared_skip":false"#,
        ))
        .unwrap();
        assert!(!j.catch_up && !j.shared_skip && j.skip_on_battery);
        let back: Job = serde_json::from_str(&serde_json::to_string(&j).unwrap()).unwrap();
        assert_eq!(back, j);

        // A config without a skip list loads, and an empty one isn't written.
        let c: Config = serde_json::from_str(r#"{"jobs":[]}"#).unwrap();
        assert!(c.skip.is_empty());
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"jobs":[]}"#);
        let c: Config =
            serde_json::from_str(r#"{"skip":{"types":["iso"],"max_size":10}}"#).unwrap();
        assert_eq!(c.skip.types, ["iso"]);
        assert_eq!(c.skip.max_size, Some(10));
        assert!(c.skip.exclude.is_empty() && c.skip.paths.is_empty());
        assert_eq!(
            serde_json::to_string(&c.skip).unwrap(),
            r#"{"types":["iso"],"max_size":10}"#
        );
    }

    #[test]
    fn shared_skip_list_joins_the_jobs_rules() {
        let mut j: Job = serde_json::from_str(&job_json(r#","max_size":100"#)).unwrap();
        let shared = SkipList {
            types: vec!["iso".into()],
            exclude: vec!["node_modules/".into()],
            paths: vec![r"C:\a\cache".into(), r"C:\b\cache".into(), r"C:\a".into()],
            max_size: Some(50),
        };
        shared.validate().unwrap();
        let ig = j.ignore_with(r"C:\a", &shared).unwrap();
        assert!(ig.excluded("x.iso", false, 1));
        assert!(ig.excluded("p/node_modules", true, 0));
        assert!(ig.excluded("cache", true, 0));
        assert!(!ig.excluded("other/cache", true, 0), "anchored");
        assert!(ig.excluded("big.bin", false, 60), "smaller limit wins");
        assert!(!ig.excluded("ok.bin", false, 40));

        j.shared_skip = false;
        let ig = j.ignore_with(r"C:\a", &shared).unwrap();
        assert!(!ig.excluded("x.iso", false, 1));
        assert!(!ig.excluded("cache", true, 0));
        assert!(!ig.excluded("big.bin", false, 60));
        assert!(ig.excluded("big.bin", false, 160));

        let bad = SkipList {
            types: vec!["*/x".into()],
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let bad = SkipList {
            exclude: vec!["/".into()],
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}

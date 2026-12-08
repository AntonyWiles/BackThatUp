//! The Jobs tab: the jobs on the left; the chosen job on the right, split
//! into sections (files, skip, schedule, destination, options) picked from
//! a row of tabs. Everything is in the window itself; nothing floats over it.

use btu_core::{Compression, Ignore};
use btu_core::ignore::parse_size;
use btu_jobs::selection::{Selection, within};
use btu_jobs::typescan::TypeStat;
use btu_jobs::{
    Conflict, Job, Kind, NewItems, Options, PARTITION_DEFAULT_EXCLUDES, Retention, RunRecord, Schedule, SharedOptions,
    Vss,
};
use btu_scan::partitions::{self, Partition};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{self, Color32, Margin, RichText, Sense, Stroke};

use super::files::{self, Action};
use super::{details, sizer};
use super::style::{self, ACCENT, ACCENT_BG, MUTED, RED, SURFACE, SURFACE2, icon};
use super::{App, Done, PickTarget, TypesFor, job_health, now_secs, picker, schedule, skip};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Type,
    Files,
    Skip,
    Schedule,
    Destination,
    Options,
    /// Decisions, compare and copy options (mirror, update, sync).
    Rules,
    /// Every run the job's history keeps.
    History,
}

impl Section {
    pub fn parse(s: &str) -> Option<Section> {
        Some(match s {
            "type" => Section::Type,
            "files" => Section::Files,
            "skip" | "exclusions" => Section::Skip,
            "schedule" => Section::Schedule,
            "destination" => Section::Destination,
            "options" => Section::Options,
            "rules" | "decisions" => Section::Rules,
            "history" => Section::History,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Section::Type => "type",
            Section::Files => "files",
            Section::Skip => "skip",
            Section::Schedule => "schedule",
            Section::Destination => "destination",
            Section::Options => "options",
            Section::Rules => "rules",
            Section::History => "history",
        }
    }
}

pub struct Editor {
    /// The job as saved (`None` for a new job), to tell unsaved changes.
    saved: Option<Job>,
    pub(super) name: String,
    pub(super) kind: Kind,
    /// Sources and skipped paths, edited in the tree.
    pub sel: Selection,
    pub destination: String,
    pub skip: skip::Edit,
    pub sched: schedule::Edit,
    watch: bool,
    catch_up: bool,
    skip_on_battery: bool,
    shared_skip: bool,
    hyperv: bool,
    /// Git: also copy the server folder's loose-backups.
    git_loose: bool,
    /// Git: the server folder last counted, and its repos (or why not).
    git_count: Option<(String, Result<usize, String>)>,
    retention: Retention,
    pub(super) keep_deleted: bool,
    undo_days: u32,
    pub(super) conflict: Conflict,
    pub(super) check_copies: bool,
    test_restore: u32,
    verify: bool,
    compare_source: bool,
    full_verify_days: u32,
    compression: Option<Compression>,
    full_every: u32,
    image_all_sectors: bool,
    split_files: bool,
    piece_mb: u32,
    vss: Vss,
    partitions: Vec<Partition>,
    disks: Vec<partitions::Disk>,
    /// Disk numbers and their ids (`disk:<id>` sources), for disks whose
    /// partition table could be read.
    disk_ids: Vec<(u32, String)>,
    /// The disk ids are being read in the background.
    ids_wait: bool,
    /// Virtual disk files shown in the partition picker (picked or not).
    vdisks: Vec<String>,
    enabled: bool,
    error: Option<String>,
    confirm_delete: bool,
    /// Another job was clicked while this one has unsaved changes.
    switch_to: Option<Option<String>>,
    tree: files::Tree,
    /// The Exclusions section has already scrolled its tree to the job.
    excl_seen: bool,
    /// Free space where the backup goes.
    space: Space,
    pub section: Section,
    /// File types found in the job's folders.
    pub found: Option<Vec<TypeStat>>,
    /// The files pane beside the tree.
    pub details: details::Details,
    /// The live count of what the job backs up.
    pub sizer: sizer::Sizer,
    /// Each source with every rule that applies in it, for the files pane,
    /// and what they were made from.
    rules: (u64, Vec<(String, Ignore)>),
    /// Decisions, compare, copy and history options, when the job has its own.
    pub(super) options: Options,
    /// The shared set the job uses instead, by name.
    pub(super) shared_options: Option<String>,
    /// Folders that don't take every new file or folder.
    pub(super) new_items: Vec<NewItems>,
    /// The shared option sets as edited here (read from the job file when
    /// the editor is first shown), and as saved.
    pub(super) shared_sets: Option<Vec<SharedOptions>>,
    pub(super) shared_saved: Vec<SharedOptions>,
    /// The name being typed for a new or renamed shared set.
    pub(super) set_name: String,
    /// Renaming the set in use (else: making a new one).
    pub(super) set_renaming: Option<bool>,
    /// The job's run history, as last read, and when.
    pub(super) history: Option<(String, Vec<RunRecord>, Instant)>,
    /// A destination named by serial or label, the folder it is now, and when
    /// that was looked up.
    dest_found: Option<(String, String, Instant)>,
}

impl Editor {
    /// A drive came or went: list the drives again in the tree.
    pub fn refresh_drives(&mut self) {
        self.tree.refresh();
    }
}

impl Editor {
    pub fn new(job: Option<Job>) -> Editor {
        let mut ed = match job.clone() {
            Some(j) => Editor {
                saved: None,
                name: j.name.clone(),
                kind: j.kind,
                sel: j.selection(),
                destination: j.destination,
                skip: skip::Edit::new(&j.skip_types, &j.exclude, j.max_size),
                sched: schedule::Edit::new(&j.schedule),
                watch: j.watch,
                catch_up: j.catch_up,
                skip_on_battery: j.skip_on_battery,
                shared_skip: j.shared_skip,
                hyperv: j.hyperv,
                git_loose: j.git_loose,
                git_count: None,
                retention: j.retention,
                keep_deleted: j.keep_deleted,
                undo_days: j.undo_days,
                conflict: j.conflict,
                check_copies: j.check_copies,
                test_restore: j.test_restore,
                verify: j.verify,
                compare_source: j.compare_source,
                full_verify_days: j.full_verify_days,
                compression: j.compression,
                full_every: j.full_every,
                image_all_sectors: j.image_all_sectors,
                split_files: j.split_files,
                piece_mb: j.piece_mb,
                vss: j.vss,
                partitions: if j.kind == Kind::Partition {
                    partitions::list()
                } else {
                    Vec::new()
                },
                disks: Vec::new(),
                disk_ids: Vec::new(),
                ids_wait: false,
                vdisks: btu_jobs::vdisk::disk_files(&j.sources),
                enabled: j.enabled,
                error: None,
                confirm_delete: false,
                switch_to: None,
                tree: files::Tree::default(),
                excl_seen: false,
                space: Space::default(),
                section: Section::Files,
                found: None,
                details: details::Details::default(),
                sizer: sizer::Sizer::default(),
                rules: (0, Vec::new()),
                options: j.options,
                shared_options: j.shared_options.clone(),
                new_items: j.new_items.clone(),
                shared_sets: None,
                shared_saved: Vec::new(),
                set_name: String::new(),
                set_renaming: None,
                history: None,
                dest_found: None,
            },
            None => Editor {
                saved: None,
                name: String::new(),
                kind: Kind::Folders,
                sel: Selection::default(),
                destination: String::new(),
                skip: skip::Edit::new(&[], &[], None),
                sched: schedule::Edit::new(&Schedule::Daily { times: vec![2 * 60] }),
                watch: false,
                catch_up: true,
                skip_on_battery: false,
                shared_skip: true,
                hyperv: false,
                git_loose: true,
                git_count: None,
                // Keep the latest few as well as one a day, so a second run
                // today doesn't replace the first.
                retention: Retention {
                    last: 10,
                    daily: 7,
                    weekly: 4,
                    monthly: 12,
                    ..Default::default()
                },
                keep_deleted: true,
                undo_days: 30,
                conflict: Conflict::KeepBoth,
                check_copies: false,
                test_restore: 20,
                verify: true,
                compare_source: true,
                full_verify_days: 30,
                compression: None,
                // Old backups go a full one and its incrementals at a time.
                full_every: 7,
                image_all_sectors: false,
                split_files: true,
                piece_mb: 0,
                vss: Vss::Auto,
                partitions: Vec::new(),
                disks: Vec::new(),
                disk_ids: Vec::new(),
                ids_wait: false,
                vdisks: Vec::new(),
                enabled: true,
                error: None,
                confirm_delete: false,
                switch_to: None,
                tree: files::Tree::default(),
                excl_seen: false,
                space: Space::default(),
                section: Section::Type,
                found: None,
                details: details::Details::default(),
                sizer: sizer::Sizer::default(),
                rules: (0, Vec::new()),
                options: Options::default(),
                shared_options: None,
                new_items: Vec::new(),
                shared_sets: None,
                shared_saved: Vec::new(),
                set_name: String::new(),
                set_renaming: None,
                history: None,
                dest_found: None,
            },
        };
        // Compare against the job as this editor would write it, so an
        // untouched job never counts as changed.
        if job.is_some() {
            ed.saved = ed.build().ok();
            if ed.saved.is_none() {
                ed.saved = job;
            }
            // After `saved`, so a job this changes shows as needing a save.
            ed.fix_file_sources();
        }
        ed.tree.reveal(&ed.sel);
        ed.details.folder = ed.sel.sources.first().map(|s| files::shown_folder(s));
        ed.tree.selected = ed.details.folder.clone();
        ed
    }

    fn is_new(&self) -> bool {
        self.saved.is_none()
    }

    /// Unsaved changes?
    pub fn dirty(&self) -> bool {
        let sets = self.shared_sets.as_ref().is_some_and(|s| *s != self.shared_saved);
        match &self.saved {
            Some(s) => sets || self.build().ok().as_ref() != Some(s),
            None => true,
        }
    }

    /// The shared sets as edited here, once read from the job file.
    pub fn load_shared(&mut self, sets: &[SharedOptions]) {
        if self.shared_sets.is_none() {
            self.shared_sets = Some(sets.to_vec());
            self.shared_saved = sets.to_vec();
        }
    }

    /// The options the job runs with: its shared set's, or its own.
    pub fn opts(&self) -> Options {
        self.shared_options
            .as_deref()
            .and_then(|n| self.shared_sets.as_ref()?.iter().find(|s| s.name == n))
            .map_or(self.options, |s| s.options)
    }

    /// The options being edited: the shared set's (changing it changes
    /// every job that uses it), or the job's own.
    pub(super) fn opts_mut(&mut self) -> &mut Options {
        let set = self.shared_options.clone();
        match (set, self.shared_sets.as_mut()) {
            (Some(n), Some(sets)) if sets.iter().any(|s| s.name == n) => {
                &mut sets.iter_mut().find(|s| s.name == n).expect("found").options
            }
            _ => &mut self.options,
        }
    }

    /// Mirror, update and sync: their decisions, compare and copy options.
    pub(super) fn has_rules(&self) -> bool {
        matches!(self.kind, Kind::Mirror | Kind::Update | Kind::Sync)
    }

    /// Is `path` new in a folder that takes no new items of its kind?
    fn is_new_item(&self, path: &str, dir: bool) -> bool {
        let Some(r) = self
            .new_items
            .iter()
            .filter(|r| within(path, &r.folder) && !path.eq_ignore_ascii_case(r.folder.trim_end_matches('\\')))
            .max_by_key(|r| r.folder.len())
        else {
            return false;
        };
        let takes = if dir { r.folders } else { r.files };
        let rel = btu_jobs::selection::rel_within(&r.folder, path).unwrap_or_default();
        !takes && !r.known.iter().any(|k| k.eq_ignore_ascii_case(&rel))
    }

    fn build(&self) -> Result<Job, String> {
        let job = self.draft()?;
        job.validate()?;
        Ok(job)
    }

    /// The job as edited, not yet checked (it may have no destination).
    fn draft(&self) -> Result<Job, String> {
        self.skip.check()?;
        let repo_job = self.kind.uses_repo();
        let checked = self.kind.checked();
        let versions = self.kind_keeps_versions();
        let one_way = !versions;
        let is_partition = self.kind == Kind::Partition;
        // A git job has no file tree, rules or watching.
        let git = self.kind == Kind::Git;
        let job = Job {
            name: self.name.trim().to_string(),
            kind: self.kind,
            sources: self.sel.sources.clone(),
            // Only skips inside a source mean anything.
            skip: if git { Vec::new() } else { self.skips() },
            skip_types: if git { Vec::new() } else { self.skip.types.clone() },
            destination: self.destination.trim().to_string(),
            exclude: if git { Vec::new() } else { self.skip.rules() },
            max_size: if git { None } else { self.skip.max_size() },
            schedule: self.sched.build()?,
            watch: !is_partition && !git && self.watch,
            catch_up: self.catch_up,
            skip_on_battery: self.skip_on_battery,
            shared_skip: self.shared_skip,
            hyperv: self.hyperv && self.sel.sources.iter().any(|s| btu_jobs::vdisk::is_virtual(s)),
            retention: if versions {
                self.retention
            } else {
                Retention::default()
            },
            keep_deleted: self.keep_deleted,
            undo_days: if one_way && self.keep_deleted { self.undo_days } else { 0 },
            conflict: if self.kind == Kind::Sync {
                self.conflict
            } else {
                Conflict::default()
            },
            check_copies: !repo_job && self.check_copies,
            test_restore: if repo_job { self.test_restore } else { 0 },
            verify: checked && self.verify,
            // Off only means something where it can run.
            compare_source: !checked || self.compare_source,
            full_verify_days: if checked { self.full_verify_days } else { 0 },
            compression: if checked { self.compression } else { None },
            full_every: if is_partition { self.full_every } else { 0 },
            image_all_sectors: is_partition && self.image_all_sectors,
            split_files: is_partition && self.split_files,
            piece_mb: if is_partition && self.split_files { self.piece_mb } else { 0 },
            vss: if is_partition {
                Vss::Require
            } else if self.kind == Kind::Versioned {
                self.vss
            } else {
                Vss::Auto
            },
            enabled: self.enabled,
            git_loose: !git || self.git_loose,
            options: self.options,
            shared_options: self.shared_options.clone(),
            // Only rules inside a source mean anything.
            new_items: if git || is_partition {
                Vec::new()
            } else {
                self.new_items
                    .iter()
                    .filter(|n| self.sel.sources.iter().any(|s| within(&n.folder, s)))
                    .cloned()
                    .collect()
            },
        };
        Ok(job)
    }

    /// What the size count and the files pane depend on.
    fn rules_key(&self, shared: &btu_jobs::SkipList) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.sel.sources.hash(&mut h);
        self.sel.skip.hash(&mut h);
        self.skip.types.hash(&mut h);
        self.skip.rules().hash(&mut h);
        self.skip.max_size().hash(&mut h);
        self.shared_skip.hash(&mut h);
        self.new_items.hash(&mut h);
        if self.shared_skip {
            format!("{shared:?}").hash(&mut h);
        }
        h.finish()
    }

    /// Each source with all the rules that apply in it: skipped paths,
    /// file types, patterns, the size limit and the shared list.
    fn source_rules(&self, shared: &btu_jobs::SkipList) -> Vec<(String, Ignore)> {
        let Ok(job) = self.draft() else {
            return roots(&self.sel)
                .into_iter()
                .map(|(p, i)| (p.to_string_lossy().into_owned(), i))
                .collect();
        };
        self.sel
            .sources
            .iter()
            .map(|s| (s.clone(), job.ignore_with(s, shared).unwrap_or_default()))
            .collect()
    }

    /// Keep the live size count and the pane's rules up to date.
    pub fn update_count(&mut self, shared: &btu_jobs::SkipList, ctx: &egui::Context) {
        let key = self.rules_key(shared);
        if self.rules.0 != key || self.rules.1.len() != self.sel.sources.len() {
            self.rules = (key, self.source_rules(shared));
        }
        // A partition backup's size comes straight from the partition's used/total
        // volume metrics; no need to walk every file on the drive in the background.
        if matches!(self.kind, Kind::Partition | Kind::Git) {
            return;
        }
        let rules = self.rules.1.clone();
        let ctx = ctx.clone();
        self.sizer.update(
            key,
            move || rules.into_iter().map(|(s, i)| (std::path::PathBuf::from(s), i)).collect(),
            move || ctx.request_repaint(),
        );
    }

    /// Whether `path` is backed up, for the files pane.
    pub fn status(&self, path: &str, dir: bool, size: u64) -> details::Status {
        use btu_jobs::selection::Check;
        let Some(src) = self.sel.source_of(path) else {
            return details::Status::Outside;
        };
        match self.sel.check(path) {
            Check::Off => return details::Status::Unticked,
            Check::Partial => return details::Status::Partly,
            Check::On => {}
        }
        let rel = path
            .get(src.len()..)
            .unwrap_or_default()
            .trim_start_matches(['\\', '/'])
            .replace('\\', "/");
        let excluded = !rel.is_empty()
            && self
                .rules
                .1
                .iter()
                .find(|(s, _)| s.eq_ignore_ascii_case(src))
                .is_some_and(|(_, ig)| ig.excluded(&rel, dir, size));
        if !excluded {
            details::Status::In
        } else if self.is_new_item(path, dir) {
            details::Status::New
        } else {
            details::Status::Rule
        }
    }

    /// Versioned, plain-folder versions and partition: versions kept.
    pub fn kind_keeps_versions(&self) -> bool {
        self.kind.keeps_versions()
    }

    pub fn kind_many_sources(&self) -> bool {
        !self.kind.one_source()
    }

    /// Switch the job kind, keeping dependent fields valid and sensible.
    fn set_kind(&mut self, k: Kind) {
        // Git sources (a server folder, GitHub) mean nothing to other
        // kinds, and folders ticked for them nothing to a git job.
        if (k == Kind::Git) != (self.kind == Kind::Git) {
            self.sel = Selection::default();
        }
        if k == Kind::Git {
            self.watch = false;
        }
        self.kind = k;
        if !self.kind_many_sources() && self.sel.sources.len() > 1 {
            self.sel.sources.truncate(1);
        }
        if k == Kind::Partition {
            self.vss = Vss::Require;
            self.watch = false;
            if self.sel.sources.iter().any(|s| {
                partitions::normalize_root(s).is_none() && partitions::parse_disk_source(s).is_none()
            }) {
                self.sel = Selection::default();
            }
            if self.skip.rules.is_empty() {
                self.add_partition_defaults();
            }
            if self.partitions.is_empty() {
                self.partitions = partitions::list();
            }
        }
    }

    fn add_partition_defaults(&mut self) {
        for r in PARTITION_DEFAULT_EXCLUDES {
            self.skip.add_rule(r);
        }
    }

    /// Numbers of the disks the job backs up whole.
    fn whole_disks(&self) -> Vec<u32> {
        self.sel
            .sources
            .iter()
            .filter_map(|s| partitions::parse_disk_source(s))
            .filter_map(|id| self.disk_ids.iter().find(|(_, i)| i.eq_ignore_ascii_case(id)).map(|(n, _)| *n))
            .collect()
    }

    fn disk_id(&self, n: u32) -> Option<&str> {
        self.disk_ids.iter().find(|(d, _)| *d == n).map(|(_, id)| id.as_str())
    }

    /// Is `p` backed up: named, or on a disk backed up whole?
    fn is_picked(&self, p: &Partition, whole: &[u32]) -> bool {
        p.disk_number.is_some_and(|n| whole.contains(&n))
            || self
                .sel
                .sources
                .iter()
                .any(|s| partitions::normalize_root(s).is_some_and(|r| r.eq_ignore_ascii_case(&p.root)))
    }

    fn selected_partitions(&self) -> Vec<&Partition> {
        let whole = self.whole_disks();
        self.partitions.iter().filter(|p| self.is_picked(p, &whole)).collect()
    }

    fn partition_estimated_bytes(&self) -> Option<u64> {
        let parts = self.selected_partitions();
        if parts.is_empty() {
            return None;
        }
        Some(
            parts
                .iter()
                .map(|p| if self.image_all_sectors { p.size } else { p.used().unwrap_or(p.size) })
                .sum(),
        )
    }

    /// What the partition job backs up, in short: `Disk 0, E:\`.
    fn partition_summary(&self) -> String {
        let whole = self.whole_disks();
        let mut names: Vec<String> = whole.iter().map(|n| format!("Disk {n}")).collect();
        for p in self.selected_partitions() {
            if !p.disk_number.is_some_and(|n| whole.contains(&n)) {
                names.push(p.name());
            }
        }
        for s in &self.sel.sources {
            if partitions::parse_disk_source(s).is_some_and(|id| !self.disk_ids.iter().any(|(_, i)| i.eq_ignore_ascii_case(id))) {
                names.push("Disk".into());
            }
        }
        names.join(", ")
    }

    /// Add or remove one partition. On a disk backed up whole, the disk
    /// turns into its partitions less this one.
    fn toggle_partition(&mut self, root: &str) {
        let Some(p) = self.partitions.iter().find(|p| p.root.eq_ignore_ascii_case(root)).cloned() else {
            return;
        };
        let mut sources = self.sel.sources.clone();
        let whole = self.whole_disks();
        if let Some(n) = p.disk_number.filter(|n| whole.contains(n)) {
            let id = self.disk_id(n).unwrap_or_default().to_string();
            sources.retain(|s| partitions::parse_disk_source(s).is_none_or(|i| !i.eq_ignore_ascii_case(&id)));
            for o in self.partitions.iter().filter(|o| o.disk_number == Some(n) && o.can_image()) {
                if !o.root.eq_ignore_ascii_case(root) {
                    sources.push(o.root.clone());
                }
            }
        } else if let Some(i) = sources
            .iter()
            .position(|s| partitions::normalize_root(s).is_some_and(|r| r.eq_ignore_ascii_case(root)))
        {
            sources.remove(i);
        } else {
            sources.push(p.root.clone());
        }
        self.sel = Selection::new(&sources, &self.sel.skip);
    }

    /// Add or remove part `key` of the disk file `file`. A disk file backed
    /// up whole turns into its partitions less this one.
    fn toggle_vpart(&mut self, file: &str, key: &str, all: &[String]) {
        let mut sources = self.sel.sources.clone();
        let whole = sources.iter().any(|s| s.eq_ignore_ascii_case(file));
        let me = format!("{file}\\{key}");
        if whole {
            sources.retain(|s| !s.eq_ignore_ascii_case(file));
            for k in all.iter().filter(|k| !k.eq_ignore_ascii_case(key)) {
                sources.push(format!("{file}\\{k}"));
            }
        } else if let Some(i) = sources.iter().position(|s| s.eq_ignore_ascii_case(&me)) {
            sources.remove(i);
        } else {
            sources.push(me);
        }
        self.sel = Selection::new(&sources, &self.sel.skip);
    }

    /// Back up the disk file `file` whole, or stop.
    fn toggle_vdisk(&mut self, file: &str) {
        let mut sources = self.sel.sources.clone();
        let whole = sources.iter().any(|s| s.eq_ignore_ascii_case(file));
        sources.retain(|s| btu_jobs::vdisk::split(s).is_none_or(|v| !v.file.eq_ignore_ascii_case(file)));
        if !whole {
            sources.push(file.to_string());
        }
        self.sel = Selection::new(&sources, &self.sel.skip);
    }

    /// Back up disk `n` whole, or stop.
    fn toggle_disk(&mut self, n: u32) {
        let Some(id) = self.disk_id(n).map(str::to_string) else { return };
        let mut sources = self.sel.sources.clone();
        if self.whole_disks().contains(&n) {
            sources.retain(|s| partitions::parse_disk_source(s).is_none_or(|i| !i.eq_ignore_ascii_case(&id)));
        } else {
            let on_disk: Vec<String> =
                self.partitions.iter().filter(|p| p.disk_number == Some(n)).map(|p| p.root.to_ascii_lowercase()).collect();
            sources.retain(|s| partitions::normalize_root(s).is_none_or(|r| !on_disk.contains(&r.to_ascii_lowercase())));
            sources.push(partitions::disk_source(&id));
        }
        self.sel = Selection::new(&sources, &self.sel.skip);
    }

    /// Read the partitions and disks (with their ids) if not read yet.
    fn load_disks(&mut self) {
        if self.partitions.is_empty() {
            self.partitions = partitions::list();
            self.disks.clear();
        }
        if self.disks.is_empty() && !self.partitions.is_empty() {
            let mut nums: Vec<u32> = self.partitions.iter().filter_map(|p| p.disk_number).collect();
            nums.sort_unstable();
            nums.dedup();
            self.disks = nums
                .into_iter()
                .map(|n| {
                    partitions::disk(n).unwrap_or(partitions::Disk {
                        number: n,
                        ..Default::default()
                    })
                })
                .collect();
            self.disk_ids = self
                .disks
                .iter()
                .filter_map(|d| partitions::layout(d.number).filter(|l| !l.id.is_empty()).map(|l| (d.number, l.id)))
                .collect();
            if self.disk_ids.len() < self.disks.len() {
                // Not elevated: Windows' storage service still knows the
                // ids, but asking it is slow, so it is done in the background.
                self.ids_wait = true;
            }
        }
        self.poll_disk_ids();
    }

    /// Take the disk ids if the background read has them. True if they
    /// are still on the way.
    fn poll_disk_ids(&mut self) -> bool {
        if self.ids_wait
            && let Some(ids) = btu_jobs::newpart::disk_ids_now()
        {
            self.disk_ids = ids;
            self.ids_wait = false;
        }
        self.ids_wait
    }

    /// The selection as folders: a whole disk (`disk:<id>`) becomes the
    /// lettered partitions on it, which is where exclusions apply.
    /// Needs [`Editor::load_disks`] first.
    pub fn folder_sel(&self) -> Selection {
        if !self.has_disk_source() {
            return self.sel.clone();
        }
        let whole = self.whole_disks();
        let mut sources: Vec<String> =
            self.sel.sources.iter().filter(|s| partitions::parse_disk_source(s).is_none()).cloned().collect();
        for p in &self.partitions {
            if p.disk_number.is_some_and(|n| whole.contains(&n))
                && p.lettered()
                && !sources.iter().any(|s| s.eq_ignore_ascii_case(&p.root))
            {
                sources.push(p.root.clone());
            }
        }
        Selection::new(&sources, &self.sel.skip)
    }

    /// Tick or untick a path in the exclusions tree. Only what is left out
    /// changes, except that a folder mostly left out becomes what is kept
    /// of it (see [`Selection::fold`]).
    pub fn exclude(&mut self, path: &str, on: bool) -> Result<(), String> {
        if self.has_disk_source() {
            self.load_disks();
        }
        let mut f = self.folder_sel();
        if f.source_of(path).is_none() {
            return Err(format!("{path} isn't inside a folder this job backs up"));
        }
        if f.sources.iter().any(|s| btu_jobs::selection::norm(s).eq_ignore_ascii_case(&btu_jobs::selection::norm(path))) {
            return Err(format!("{path} is what this job backs up; it can't be left out"));
        }
        f.set(path, on, &files::children);
        if self.kind_many_sources() && !self.has_disk_source() {
            // Leaving out most of a folder keeps the rest instead.
            f.fold(&files::children);
            self.sel = f;
        } else {
            self.sel = Selection::new(&self.sel.sources, &f.skip);
        }
        Ok(())
    }

    fn has_disk_source(&self) -> bool {
        self.sel.sources.iter().any(|s| partitions::parse_disk_source(s).is_some())
    }

    /// Skipped paths that are inside a source. With a whole disk whose
    /// partitions aren't known yet, all of them are kept.
    fn skips(&self) -> Vec<String> {
        if self.has_disk_source() && self.disk_ids.is_empty() {
            return self.sel.skip.clone();
        }
        let f = self.folder_sel();
        f.skip.iter().filter(|k| f.sources.iter().any(|s| within(k, s))).cloned().collect()
    }

    /// Tick or untick a path in the tree. Mirror and sync jobs have exactly
    /// one source, so ticking a folder outside it makes that the source.
    pub fn tick(&mut self, path: &str, on: bool) {
        if on {
            // Ticked by hand: not "new" to any folder that takes no new items.
            btu_jobs::options::know(&mut self.new_items, path);
        }
        if on && !self.kind_many_sources() && self.sel.source_of(path).is_none() {
            self.sel = Selection::default();
        }
        if self.kind_many_sources() {
            // Versions and plain-folder jobs take files as they are.
            self.sel.set(path, on, &files::children);
            self.sel.fold(&files::children);
        } else if on && files::is_file(path) {
            // One folder only: the file's folder, the rest of it left out.
            self.sel.tick_file(path, &files::children);
        } else {
            self.sel.set(path, on, &files::children);
        }
    }

    /// Tidy a job when it is opened. Jobs that take several sources: a
    /// folder mostly left out becomes what is kept of it (jobs saved while
    /// ticking a file meant "its folder, less everything else"). Mirror,
    /// update and sync: a file source becomes its folder, the rest of it
    /// left out.
    fn fix_file_sources(&mut self) {
        if matches!(self.kind, Kind::Partition | Kind::Git) {
            return;
        }
        if self.kind_many_sources() {
            self.sel.fold(&files::children);
            return;
        }
        let files: Vec<String> = self.sel.sources.iter().filter(|s| files::is_file(s)).cloned().collect();
        for f in files {
            self.sel.sources.retain(|s| *s != f);
            self.sel.tick_file(&f, &files::children);
        }
    }

    /// Leave a path out. It has to be inside a folder the job backs up.
    pub fn skip_path(&mut self, path: &str) -> Result<(), String> {
        self.exclude(path, false)
    }

    /// The folders to look for file types in, each with its skipped paths.
    pub fn scan_roots(&self) -> Vec<(std::path::PathBuf, Ignore)> {
        roots(&self.folder_sel())
    }
}

/// Each source with only its skipped paths as rules (file types and
/// patterns are left in, so the scan shows them too).
pub fn roots(sel: &Selection) -> Vec<(std::path::PathBuf, Ignore)> {
    sel.sources
        .iter()
        .map(|s| {
            let mut ig = Ignore::new();
            for r in sel.rules_for(s) {
                let _ = ig.add(&r);
            }
            (std::path::PathBuf::from(s), ig)
        })
        .collect()
}

/// Open the Jobs tab on a job (`None`: a new one), unless the open one has
/// unsaved changes: then ask first.
pub fn open(app: &mut App, name: Option<&str>) {
    app.tab = super::Tab::Jobs;
    if let Some(ed) = app.editor.as_mut()
        && ed.dirty()
        && ed.saved.as_ref().map(|j| j.name.as_str()) != name
    {
        ed.switch_to = Some(name.map(str::to_owned));
        return;
    }
    let job = name.and_then(|n| app.cfg.jobs.iter().find(|j| j.name == n).cloned());
    app.editor = Some(Editor::new(job));
}

/// Open the Jobs tab on a new job that backs up `paths` (from the backup
/// commander). Files and folders are ticked; the job is named after the
/// first one.
pub fn open_new_with(app: &mut App, paths: &[String]) -> Result<String, String> {
    open(app, None);
    let Some(ed) = app.editor.as_mut().filter(|ed| ed.is_new() && ed.switch_to.is_none()) else {
        return Err("Save or discard the job that is open first".into());
    };
    ed.sel = Selection::default();
    for p in paths {
        ed.tick(p, true);
    }
    if ed.name.trim().is_empty()
        && let Some(first) = paths.first()
    {
        let p = std::path::Path::new(first);
        ed.name = match p.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => format!("Drive {}", first.trim_end_matches(['\\', ':'])),
        };
    }
    ed.tree.reveal(&ed.sel);
    ed.details.folder = ed.sel.sources.first().map(|s| files::shown_folder(s));
    ed.tree.selected = ed.details.folder.clone();
    ed.section = Section::Type;
    Ok(format!(
        "new job for {}: pick the type of backup and where it goes, then save",
        if paths.len() == 1 { paths[0].clone() } else { format!("{} items", paths.len()) }
    ))
}

/// Open a job straight at one section.
pub fn open_at(app: &mut App, name: &str, section: Section) {
    open(app, Some(name));
    if let Some(ed) = app.editor.as_mut()
        && ed.original_name() == Some(name)
    {
        ed.section = section;
    }
}

pub const SCAN_TITLE: &str = "Looking for file types";

/// Count the file types in the open job's folders, in the background.
pub fn start_scan(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let roots = ed.scan_roots();
    if roots.is_empty() {
        return Err("Tick some folders first".into());
    }
    spawn_scan(app, ctx, roots, TypesFor::Job);
    Ok("scanning".into())
}

pub fn spawn_scan(
    app: &mut App,
    ctx: &egui::Context,
    roots: Vec<(std::path::PathBuf, Ignore)>,
    target: TypesFor,
) {
    app.spawn(ctx, SCAN_TITLE, None, move |set, cancel| {
        let found = btu_jobs::typescan::scan_types(&roots, cancel, &mut |n| {
            set(format!("{n} files looked at"))
        });
        Done::Types(target, found)
    });
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    if app.editor.is_none() {
        let first = app.cfg.jobs.first().cloned();
        app.editor = Some(Editor::new(first));
    }
    job_list(app, ui);

    let mut save = false;
    let mut revert = false;
    let mut delete = false;
    let mut run = false;
    let mut scan = false;
    let mut open_shared = false;
    let busy = app.busy();
    let elevated = app.prefs.elevated;
    let scanning = app.task.as_ref().is_some_and(|t| t.title == SCAN_TITLE);
    let shared_n = app.cfg.skip.types.len()
        + app.cfg.skip.exclude.len()
        + app.cfg.skip.paths.len()
        + usize::from(app.cfg.skip.max_size.is_some());
    let last = app
        .editor
        .as_ref()
        .and_then(|e| e.original_name())
        .and_then(|n| app.state.last.get(n))
        .map(|r| r.started);
    let drops = std::mem::take(&mut app.drops);
    let store = app.store.clone();
    let others_using: Vec<(String, String)> = app
        .cfg
        .jobs
        .iter()
        .filter_map(|j| Some((j.name.clone(), j.shared_options.clone()?)))
        .collect();
    let Some(ed) = app.editor.as_mut() else { return };
    if ed.poll_disk_ids() {
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
    ed.load_shared(&app.cfg.shared);
    ed.update_count(&app.cfg.skip, ctx);

    // Unsaved changes and another job was clicked.
    let mut switch: Option<(Option<String>, bool)> = None;
    if let Some(to) = ed.switch_to.clone() {
        egui::Panel::top("unsaved_prompt").show(ui, |ui| {
            egui::Frame::new()
                .fill(if style::is_light() { Color32::from_rgb(255, 240, 204) } else { Color32::from_rgb(70, 54, 20) })
                .corner_radius(8)
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(icon::WARNING).color(style::AMBER()).size(16.0));
                        ui.label(
                            RichText::new(format!(
                                "Unsaved changes in '{}'",
                                if ed.name.is_empty() { "New job" } else { &ed.name }
                            ))
                            .strong(),
                        );
                        if style::primary(ui, true, icon::SAVE, "Save").clicked() {
                            switch = Some((to.clone(), true));
                        }
                        if style::danger(ui, false, icon::DELETE, "Throw away").clicked() {
                            switch = Some((to.clone(), false));
                        }
                        if style::button(ui, icon::EDIT, "Keep editing").clicked() {
                            ed.switch_to = None;
                        }
                    });
                });
            ui.add_space(6.0);
        });
    }

    // Bottom bar: save, undo, remove.
    egui::Panel::bottom("job_actions").show(ui, |ui| {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let dirty = ed.dirty();
            if style::primary(ui, dirty, icon::SAVE, "Save").clicked() {
                save = true;
            }
            if !ed.is_new()
                && ui
                    .add_enabled(dirty, egui::Button::new(style::label(icon::UNDO, "Undo changes")))
                    .clicked()
            {
                revert = true;
            }
            if let Some(e) = &ed.error {
                ui.colored_label(RED(), style::label(icon::WARNING, e));
            } else if let Err(e) = ed.build() {
                ui.colored_label(style::AMBER(), style::label(icon::WARNING, &e));
            } else if dirty && !ed.is_new() {
                style::badge(ui, "Unsaved", Color32::WHITE, Color32::from_rgb(120, 90, 30));
            }
            if !ed.is_new() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ed.confirm_delete {
                        if style::button(ui, icon::CLOSE, "Cancel").clicked() {
                            ed.confirm_delete = false;
                        }
                        if style::danger(ui, true, icon::DELETE, "Remove job (backups stay)")
                            .clicked()
                        {
                            delete = true;
                        }
                    } else if style::danger(ui, false, icon::DELETE, "Remove job").clicked() {
                        ed.confirm_delete = true;
                    }
                });
            }
        });
        ui.add_space(4.0);
    });

    // Header: name, on/off, run; then the section tabs.
    egui::Panel::top("job_header").show(ui, |ui| {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut ed.name)
                    .font(egui::FontId::new(20.0, style::semibold()))
                    .desired_width(340.0)
                    .margin(Margin::symmetric(8, 4)),
            );
            ui.add_space(8.0);
            let (ic, word) = kind_word(ed.kind);
            style::badge(ui, &style::label(ic, word), MUTED(), SURFACE2());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !ed.is_new() {
                    let can = !busy && !ed.dirty();
                    if style::primary(ui, can, icon::PLAY, "Run now")
                        .on_disabled_hover_text(if busy { "Busy" } else { "Save first" })
                        .clicked()
                    {
                        run = true;
                    }
                }
                ui.add_space(8.0);
                style::switch_row(ui, &mut ed.enabled, icon::POWER, "On");
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // The tabs share the width (a git job has no exclusions or
            // options; only mirror, update and sync have rules).
            let git = ed.kind == Kind::Git;
            let n_tabs = if git { 5.0 } else { 7.0 } + if ed.has_rules() { 1.0 } else { 0.0 };
            let tab_w = ((ui.available_width() - (n_tabs - 1.0) * 6.0) / n_tabs - 30.0).max(90.0);
            let files_sub = if git {
                let server = ed.sel.sources.iter().any(|s| !btu_git::is_github(s));
                let github = ed.sel.sources.iter().any(|s| btu_git::is_github(s));
                match (server, github) {
                    (true, true) => ("Git server and GitHub".to_string(), false),
                    (true, false) => ("Git server".to_string(), false),
                    (false, true) => ("GitHub".to_string(), false),
                    (false, false) => ("Nothing chosen".to_string(), true),
                }
            } else if ed.kind == Kind::Partition {
                if ed.sel.sources.is_empty() {
                    ("Pick a partition".to_string(), true)
                } else {
                    let what = ed.partition_summary();
                    match ed.partition_estimated_bytes() {
                        Some(b) => (format!("{what} · {}", btu_scan::human_bytes(b)), false),
                        None => (what, false),
                    }
                }
            } else {
                let sources = ed.sel.sources.clone();
                let nfiles = sources.iter().filter(|s| ed.tree.is_file(s)).count();
                let raw = if sources.is_empty() {
                    ("Nothing ticked".to_string(), true)
                } else {
                    (count_sources(sources.len() - nfiles, nfiles), false)
                };
                if raw.1 {
                    raw
                } else {
                    let c = ed.sizer.count();
                    (
                        format!(
                            "{}, {}{}",
                            raw.0,
                            btu_scan::human_bytes(c.bytes),
                            if c.done { "" } else { "…" }
                        ),
                        false,
                    )
                }
            };
            let skip_n = ed.skip.count() + ed.skips().len();
            let skip_sub = if ed.shared_skip && shared_n > 0 {
                format!("{skip_n} + {shared_n} shared")
            } else {
                format!("{skip_n} things")
            };
            let sched_sub = ed
                .sched
                .build()
                .map(|s| s.describe())
                .unwrap_or_else(|e| e.trim_start_matches("Schedule: ").to_string());
            let dest_sub = if ed.destination.trim().is_empty() {
                ("Not set".to_string(), true)
            } else {
                (short_path(&ed.destination), false)
            };
            let opt_sub = if ed.kind.checked() {
                let comp = ed.compression.unwrap_or(Compression::DEFAULT).as_str();
                let checks = if ed.compare_source || ed.verify || ed.test_restore > 0 || ed.full_verify_days > 0 {
                    "checks on"
                } else {
                    "no checks"
                };
                format!("{comp}, {checks}")
            } else if ed.check_copies {
                "Copies checked".to_string()
            } else {
                "Defaults".to_string()
            };
            let dest_sub = if dest_sub.1 {
                dest_sub
            } else if ed.kind_keeps_versions() {
                (format!("{}, {}", dest_sub.0, versions_words(ed.retention)), false)
            } else {
                dest_sub
            };
            let (_, type_sub) = kind_word(ed.kind);
            let rules_sub = {
                let o = ed.opts();
                let mut v = Vec::new();
                if let Some(n) = &ed.shared_options {
                    v.push(format!("shared: {n}"));
                } else if o.decisions.is_default() {
                    v.push("Default decisions".to_string());
                } else {
                    v.push("Own decisions".to_string());
                }
                if o.compare.content {
                    v.push("by content".to_string());
                }
                v.join(", ")
            };
            let hist_sub = match ed.history.as_ref().filter(|h| Some(h.0.as_str()) == ed.original_name()) {
                Some((_, runs, _)) => format!("{} runs kept", runs.len()),
                None => format!("Last {} runs", ed.opts().keep_runs),
            };
            let (files_ic, files_title) = if git {
                (icon::CODE, "Repositories")
            } else if ed.kind == Kind::Partition {
                (icon::DISC, "Partition")
            } else {
                (icon::FOLDER, "What to back up")
            };
            let opt_title = if ed.kind.checked() {
                "Options"
            } else {
                "Checks"
            };
            for (s, ic, title, (sub, warn)) in [
                (Section::Type, kind_word(ed.kind).0, "Type of backup", (type_sub.to_string(), false)),
                (Section::Destination, icon::DRIVE, "Destination", dest_sub),
                (Section::Files, files_ic, files_title, files_sub),
                (Section::Skip, icon::BLOCK, "Exclusions", (skip_sub, false)),
                (Section::Schedule, icon::CALENDAR, "Schedule", (sched_sub, false)),
                (Section::Options, icon::SETTINGS, opt_title, (opt_sub, false)),
                (Section::Rules, icon::SLIDERS, "Decisions", (rules_sub, false)),
                (Section::History, icon::HISTORY, "History", (hist_sub, false)),
            ] {
                if git && matches!(s, Section::Skip | Section::Options) {
                    continue;
                }
                if s == Section::Rules && !ed.has_rules() {
                    continue;
                }
                if section_tab(ui, tab_w, ed.section == s, ic, title, &sub, warn).clicked() {
                    ed.section = s;
                }
            }
        });
        ui.add_space(8.0);
    });

    egui::CentralPanel::default().show(ui, |ui| {
        ui.add_space(4.0);
        if ed.section != Section::Skip {
            ed.excl_seen = false;
        }
        if ed.kind == Kind::Git && matches!(ed.section, Section::Skip | Section::Options) {
            ed.section = Section::Files;
        }
        if ed.section == Section::Rules && !ed.has_rules() {
            ed.section = Section::Options;
        }
        match ed.section {
            Section::Files => {
                if ed.kind == Kind::Git {
                    egui::ScrollArea::vertical()
                        .id_salt("git_scroll")
                        .show(ui, |ui| git_sources(ed, &mut app.picker, ui));
                } else if ed.kind == Kind::Partition {
                    egui::ScrollArea::vertical()
                        .id_salt("partition_scroll")
                        .show(ui, |ui| pick_partition(ed, ui));
                } else {
                    for p in &drops {
                        ed.tick(p, true);
                    }
                    what_to_back_up(ed, &mut app.picker, ui);
                }
            }
            Section::Skip => {
                if ed.has_disk_source() {
                    ed.load_disks();
                }
                let fsel = ed.folder_sel();
                if !ed.excl_seen && !ed.ids_wait {
                    ed.tree.open_sources(&fsel);
                    ed.excl_seen = true;
                }
                if ed.kind == Kind::Partition {
                    egui::Frame::new()
                        .fill(SURFACE())
                        .stroke(Stroke::new(1.0, style::BORDER()))
                        .corner_radius(8)
                        .inner_margin(Margin::symmetric(12, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(icon::INFO).color(ACCENT()));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if style::button(ui, icon::SHIELD, "Add Windows defaults")
                                            .clicked()
                                        {
                                            ed.add_partition_defaults();
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(6.0);
                }
                let mut errors = Vec::new();
                let paths = ed.skips();
                let start = fsel.sources.first().map(|s| files::shown_folder(s)).unwrap_or_default();
                let mut acts = skip::show(
                    ui,
                    &mut ed.skip,
                    skip::Ctx {
                        paths: &paths,
                        tree: Some((&mut ed.tree, &fsel)),
                        shared: Some((&mut ed.shared_skip, shared_n)),
                        found: ed.found.as_deref(),
                        scanning,
                        picker: &mut app.picker,
                        target: PickTarget::JobSkip,
                        start: &start,
                        scan_label: "Found in this job",
                    },
                );
                acts.extend(drops.iter().cloned().map(skip::Act::AddPath));
                for a in acts {
                    match a {
                        skip::Act::AddPath(p) => {
                            if let Err(e) = ed.skip_path(&p) {
                                errors.push(e);
                            }
                        }
                        skip::Act::Set(p, on) => {
                            if let Err(e) = ed.exclude(&p, on) {
                                errors.push(e);
                            }
                        }
                        skip::Act::RemovePath(p) => {
                            if let Err(e) = ed.exclude(&p, true) {
                                errors.push(e);
                            }
                        }
                        skip::Act::Reveal(p) => ed.tree.reveal_path(&p),
                        skip::Act::Scan => scan = true,
                        skip::Act::OpenShared => open_shared = true,
                    }
                }
                if let Some(e) = errors.pop() {
                    ed.error = Some(e);
                }
            }
            Section::Schedule => {
                egui::ScrollArea::vertical()
                    .id_salt("schedule_scroll")
                    .show(ui, |ui| {
                        schedule::show(
                            ui,
                            &mut ed.sched,
                            schedule::Extras {
                                watch: &mut ed.watch,
                                allow_watch: !matches!(ed.kind, Kind::Partition | Kind::Git),
                                catch_up: &mut ed.catch_up,
                                skip_on_battery: &mut ed.skip_on_battery,
                                last,
                            },
                            now_secs(),
                        );
                    });
            }
            Section::Type => {
                egui::ScrollArea::vertical()
                    .id_salt("type_scroll")
                    .show(ui, |ui| type_of_backup(ed, ui));
            }
            Section::Destination => {
                egui::ScrollArea::vertical()
                    .id_salt("dest_scroll")
                    .show(ui, |ui| destination(ed, &mut app.picker, ui));
            }
            Section::Options => {
                egui::ScrollArea::vertical()
                    .id_salt("options_scroll")
                    .show(ui, |ui| options(ed, elevated, ui));
            }
            Section::Rules => {
                egui::ScrollArea::vertical()
                    .id_salt("rules_scroll")
                    .show(ui, |ui| super::rules::show(ed, &others_using, ui));
            }
            Section::History => super::rules::history(ed, &store, ui),
        }
    });

    if let Some((to, keep)) = switch {
        if keep && let Err(e) = save_editor(app) {
            if let Some(ed) = app.editor.as_mut() {
                ed.error = Some(e);
                ed.switch_to = None;
            }
            return;
        }
        app.editor = None;
        open(app, to.as_deref());
        return;
    }
    if revert {
        let saved = app.editor.as_ref().and_then(|e| e.saved.clone());
        let section = app.editor.as_ref().map(|e| e.section);
        let name = saved.map(|j| j.name);
        let job = name.and_then(|n| app.cfg.jobs.iter().find(|j| j.name == n).cloned());
        let mut ed = Editor::new(job);
        if let Some(s) = section {
            ed.section = s;
        }
        app.editor = Some(ed);
    }
    if delete && let Err(e) = delete_job(app) {
        app.toast(e, false);
    }
    if save
        && let Err(e) = save_editor(app)
        && let Some(ed) = app.editor.as_mut()
    {
        ed.error = Some(e);
    }
    if run && let Some(job) = app.editor.as_ref().and_then(|e| e.saved.clone()) {
        app.run_jobs(ctx, vec![job]);
    }
    if scan && let Err(e) = start_scan(app, ctx) {
        app.toast(e, false);
    }
    if open_shared {
        app.tab = super::Tab::Skip;
    }
}

/// The icon and short name of each type of backup, in plain words.
pub fn kind_word(k: Kind) -> (&'static str, &'static str) {
    match k {
        Kind::Folders => (icon::FOLDER, "Versions in plain folders"),
        Kind::Versioned => (icon::LIBRARY, "Versions, compressed"),
        Kind::Partition => (icon::DISC, "Partition"),
        Kind::Mirror => (icon::COPY, "Mirror"),
        Kind::Update => (icon::FORWARD, "Copy new and changed"),
        Kind::Sync => (icon::SYNC, "Two-way sync"),
        Kind::Git => (icon::CODE, "Git repositories"),
    }
}

/// "keeps 10 latest, 7 daily…" or "keeps every version".
fn versions_words(r: Retention) -> String {
    let mut parts = Vec::new();
    for (n, w) in [
        (r.last, "latest"),
        (r.hourly, "hourly"),
        (r.daily, "daily"),
        (r.weekly, "weekly"),
        (r.monthly, "monthly"),
        (r.yearly, "yearly"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {w}"));
        }
    }
    if parts.is_empty() {
        "keeps every version".to_string()
    } else {
        format!("keeps {}", parts.join(", "))
    }
}

/// `E:\Backups\docs` -> `E:\…\docs`.
fn short_path(p: &str) -> String {
    let p = p.trim();
    let parts: Vec<&str> = p.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        p.to_string()
    } else {
        format!("{}\\…\\{}", parts[0], parts[parts.len() - 1])
    }
}

/// One of the section tabs: an icon, a word and a short summary below.
fn section_tab(
    ui: &mut egui::Ui,
    width: f32,
    selected: bool,
    ic: &str,
    title: &str,
    sub: &str,
    warn: bool,
) -> egui::Response {
    let fill = if selected { ACCENT_BG() } else { SURFACE() };
    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(
            1.0,
            if selected { ACCENT() } else { style::BORDER() },
        ))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.set_width(width);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(ic).size(14.5).color(if selected {
                        style::ON_TINT()
                    } else {
                        ACCENT()
                    }));
                    ui.label(RichText::new(title).family(style::semibold()).size(13.5));
                });
                ui.add(
                    egui::Label::new(RichText::new(sub).size(11.5).color(if warn {
                        style::AMBER()
                    } else {
                        MUTED()
                    }))
                    .truncate(),
                );
            });
        })
        .response
        .interact(Sense::click());
    if resp.hovered() && !selected {
        ui.painter().rect_stroke(
            resp.rect,
            10,
            Stroke::new(1.0, MUTED()),
            egui::StrokeKind::Inside,
        );
    }
    resp
}

/// The jobs, with their health, and "New job".
fn job_list(app: &mut App, ui: &mut egui::Ui) {
    let now = now_secs();
    let current = app
        .editor
        .as_ref()
        .map(|e| e.saved.as_ref().map(|j| j.name.clone()));
    let mut pick: Option<Option<String>> = None;
    egui::Panel::left("job_list")
        .default_size(270.0)
        .min_size(220.0)
        .show(ui, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Jobs").family(style::semibold()).size(16.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::primary(ui, true, icon::ADD, "New job").clicked() {
                        pick = Some(None);
                    }
                });
            });
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("job_list_scroll")
                .show(ui, |ui| {
                    if current == Some(None) {
                        job_card(
                            ui,
                            true,
                            MUTED(),
                            "New job",
                            icon::ADD,
                            "Not saved yet",
                            None,
                        );
                    }
                    for j in &app.cfg.jobs {
                        let (color, health) = job_health(j, &app.state, now);
                        let selected = current.as_ref() == Some(&Some(j.name.clone()));
                        let next = btu_jobs::next_run(j, &app.state, now).map(|t| {
                            if t <= now + 30 {
                                "Due now".to_string()
                            } else {
                                format!("Next: {}", schedule::when(t, now))
                            }
                        });
                        let (ic, _) = kind_word(j.kind);
                        let r = job_card(
                            ui,
                            selected,
                            color,
                            &j.name,
                            ic,
                            &j.schedule.describe(),
                            next.as_deref(),
                        )
                        .on_hover_text(health);
                        super::menu::job_menu(&r, &j.name, j.enabled);
                        if r.clicked() && !selected {
                            pick = Some(Some(j.name.clone()));
                        }
                    }
                });
        });
    if let Some(p) = pick {
        open(app, p.as_deref());
    }
}

fn job_card(
    ui: &mut egui::Ui,
    selected: bool,
    dot: Color32,
    name: &str,
    ic: &str,
    line: &str,
    next: Option<&str>,
) -> egui::Response {
    let r = egui::Frame::new()
        .fill(if selected { ACCENT_BG() } else { SURFACE() })
        .stroke(Stroke::new(
            1.0,
            if selected { ACCENT() } else { style::BORDER() },
        ))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                style::dot(ui, dot, 5.0);
                ui.add(
                    egui::Label::new(RichText::new(name).family(style::semibold()).size(13.5))
                        .truncate(),
                );
            });
            ui.add(
                egui::Label::new(RichText::new(style::label(ic, line)).size(11.5).color(MUTED()))
                    .truncate(),
            );
            if let Some(n) = next {
                ui.label(
                    RichText::new(style::label(icon::CLOCK, n))
                        .size(11.5)
                        .color(MUTED()),
                );
            }
        })
        .response
        .interact(Sense::click());
    if r.hovered() && !selected {
        ui.painter()
            .rect_stroke(r.rect, 10, Stroke::new(1.0, MUTED()), egui::StrokeKind::Inside);
    }
    ui.add_space(4.0);
    r
}

/// The type of backup: one card per type, then what that type can do.
fn type_of_backup(ed: &mut Editor, ui: &mut egui::Ui) {
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::SLIDERS, "Type of backup");
        // Up to 3 cards per row.
        let kinds = [
            Kind::Folders,
            Kind::Versioned,
            Kind::Partition,
            Kind::Mirror,
            Kind::Update,
            Kind::Sync,
            Kind::Git,
        ];
        let gap = ui.spacing().item_spacing.x;
        let per_row = (((ui.available_width() + gap) / (220.0 + 30.0 + gap)) as usize).clamp(1, 3);
        let card_w = (ui.available_width() + gap) / per_row as f32 - gap - 30.0;
        for row in kinds.chunks(per_row) {
          ui.horizontal(|ui| {
            for &k in row {
                let (ic, title) = kind_word(k);
                let sel = ed.kind == k;
                let r = egui::Frame::new()
                    .fill(if sel { ACCENT_BG() } else { style::FIELD() })
                    .stroke(Stroke::new(
                        if sel { 2.0 } else { 1.0 },
                        if sel { ACCENT() } else { style::BORDER() },
                    ))
                    .corner_radius(10)
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(card_w);
                        ui.set_min_height(118.0);
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(ic).size(20.0).color(if sel {
                                    style::ON_TINT()
                                } else {
                                    ACCENT()
                                }));
                            });
                            ui.label(RichText::new(title).family(style::semibold()).size(14.5));
                        });
                    })
                    .response
                    .interact(Sense::click());
                if r.hovered() && !sel {
                    ui.painter().rect_stroke(
                        r.rect,
                        10,
                        Stroke::new(1.0, MUTED()),
                        egui::StrokeKind::Inside,
                    );
                }
                if r.clicked() {
                    ed.set_kind(k);
                }
            }
          });
        }
    });
    if ed.kind == Kind::Partition {
        ui.add_space(10.0);
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::DISC, "Full and incremental");
            ui.horizontal(|ui| {
                let mut on = ed.full_every > 0;
                if style::switch_row(ui, &mut on, "", "Full backup every").changed() {
                    ed.full_every = if on { 7 } else { 0 };
                }
                ui.add_enabled_ui(on, |ui| {
                    ui.add(egui::DragValue::new(&mut ed.full_every).range(0..=1000));
                    ui.label(RichText::new("backups").color(MUTED()));
                });
            });
            ui.horizontal(|ui| {
                style::switch_row(ui, &mut ed.image_all_sectors, "", "Include free space");
            });
        });
        ui.add_space(10.0);
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::COPY, "Backup files");
            ui.horizontal(|ui| {
                style::switch_row(ui, &mut ed.split_files, "", "Each backup in its own file");
            });
            ui.label(
                RichText::new(if ed.split_files {
                    "A backup's file is written once and never changed. Old backups are deleted a full backup and the incrementals after it at a time."
                } else {
                    "Every backup goes into one file, which grows and is rewritten to give back space."
                })
                .color(MUTED()),
            );
            if ed.split_files {
                ui.horizontal(|ui| {
                    let mut on = ed.piece_mb > 0;
                    if style::switch_row(ui, &mut on, "", "Cut files into pieces of").changed() {
                        ed.piece_mb = if on { 4096 } else { 0 };
                    }
                    if on {
                        let min = (btu_core::split::MIN_PIECE >> 20) as u32;
                        ui.add(egui::DragValue::new(&mut ed.piece_mb).range(min..=1_048_576).speed(64));
                        ui.label(RichText::new("MB").color(MUTED()));
                    }
                });
                if ed.full_every == 0 && !ed.retention.is_empty() {
                    ui.colored_label(
                        style::AMBER(),
                        style::label(
                            icon::WARNING,
                            "With no full backups after the first, old backups can't be deleted: turn on Full backup every.",
                        ),
                    );
                }
            }
        });
    }
    if ed.kind == Kind::Sync {
        ui.add_space(10.0);
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::SYNC, "When a file changed on both sides");
            style::segmented(
                ui,
                &mut ed.conflict,
                &[
                    (Conflict::KeepBoth, icon::COPY, "Keep both copies"),
                    (Conflict::Newer, icon::CLOCK, "Newer one wins"),
                    (Conflict::Source, icon::FORWARD, "Source wins"),
                    (Conflict::Dest, icon::BACK, "Destination wins"),
                    (Conflict::Skip, icon::BLOCK, "Leave both"),
                ],
            );
        });
    }
}

/// Where the backup goes, how much room it has, and what is kept there.
fn destination(ed: &mut Editor, pick: &mut Option<picker::Picker>, ui: &mut egui::Ui) {
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(
            ui,
            icon::DRIVE,
            match ed.kind {
                Kind::Versioned | Kind::Folders | Kind::Partition | Kind::Git => "Save backups in",
                Kind::Mirror | Kind::Update => "Copy to",
                Kind::Sync => "Keep in sync with",
            },
        );
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut ed.destination)
                    .desired_width(460.0)
                    .margin(Margin::symmetric(8, 5)),
            );
            picker::button(pick, ui, PickTarget::EditorDest, &ed.destination);
            // The same folder named by its drive's serial number or label, so
            // it is found when the drive gets another letter.
            ui.menu_button(style::label(icon::DRIVE, "Alternatives"), |ui| {
                    let alts = btu_jobs::volume::alternatives(ed.destination.trim());
                    if alts.len() < 2 {
                        ui.label(RichText::new("Only drives with a letter on this PC have a serial number and label").color(MUTED()));
                    }
                    let mut picked = None;
                    for a in alts.iter() {
                        let words = if a.starts_with("%SERIAL=") {
                            "by its volume serial number"
                        } else if a.starts_with("%LABEL=") {
                            "by its label"
                        } else {
                            "by its drive letter"
                        };
                        if ui
                            .add(egui::Button::new(RichText::new(a).monospace()).selected(*a == ed.destination.trim()))
                            .on_hover_text(format!("Name the drive {words}"))
                            .clicked()
                        {
                            picked = Some(a.clone());
                        }
                    }
                    if let Some(p) = picked {
                        ed.destination = p;
                        ui.close();
                    }
                })
                .response
                .on_hover_text("Name the drive by its serial number or label instead of its letter");
        });
        if let Some(p) = picker::inline(pick, ui, PickTarget::EditorDest) {
            ed.destination = p;
        }
        if let Some(w) = btu_jobs::volume::describe(&ed.destination) {
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::INFO).color(ACCENT()));
                ui.label(format!("On {w}, whatever letter it has."));
            });
        }
        if ed.kind == Kind::Partition && !ed.destination.trim().is_empty() {
            let file = btu_jobs::config::backup_file_for(ed.name.trim(), ed.destination.trim());
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::DISC).color(MUTED()));
                ui.label(RichText::new(file.display().to_string()).monospace());
            });
        }
        let free = ed.space.get(&ed.destination, ui.ctx());
        if let Some((free, total)) = free {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::DRIVE).color(MUTED()));
                style::bar(ui, 220.0, 1.0 - free as f32 / total.max(1) as f32, ACCENT());
                ui.label(
                    RichText::new(format!(
                        "{} free of {}",
                        btu_scan::human_bytes(free),
                        btu_scan::human_bytes(total)
                    ))
                    .color(MUTED()),
                );
            });
        }
        if ed.kind == Kind::Git {
            return;
        }
        let (est_bytes, est_done) = if ed.kind == Kind::Partition {
            (ed.partition_estimated_bytes().unwrap_or(0), true)
        } else {
            let c = ed.sizer.count();
            (c.bytes, c.done)
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(if ed.kind == Kind::Partition { icon::DISC } else { icon::FOLDER }).color(MUTED()));
            let what = if ed.kind.uses_repo() {
                "The first backup needs up to"
            } else {
                "The first backup needs about"
            };
            ui.label(format!("{what} {}", btu_scan::human_bytes(est_bytes)));
            if !est_done {
                super::busy_marker(ui);
                ui.label(RichText::new("still counting").size(11.5).color(MUTED()));
            }
            if let Some((free, _)) = free
                && est_bytes > free
            {
                ui.colored_label(style::AMBER(), style::label(icon::WARNING, "more than is free"));
            }
        });
    });
    ui.add_space(10.0);
    if ed.kind == Kind::Git {
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::HISTORY, "What is kept");
            ui.label(
                RichText::new(
                    "Each run makes a dated folder holding only the repositories that changed since their last backup; its manifest.csv names the earlier folder holding each unchanged one. Nothing is deleted: remove old folders on the Destinations page once a newer one holds every repository.",
                )
                .color(MUTED()),
            );
        });
    } else if ed.kind_keeps_versions() {
        versions_to_keep(ed, ui);
    } else {
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::UNDO, "Undo folder");
            style::switch_row(
                ui,
                &mut ed.keep_deleted,
                icon::DELETE,
                "Keep files that get deleted or replaced in the destination",
            );
            ui.add_enabled_ui(ed.keep_deleted, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(46.0);
                    let mut forever = ed.undo_days == 0;
                    if ui.checkbox(&mut forever, "Forever").changed() {
                        ed.undo_days = if forever { 0 } else { 30 };
                    }
                    if !forever {
                        ui.label(RichText::new("for").color(MUTED()));
                        ui.add(egui::DragValue::new(&mut ed.undo_days).range(1..=3650));
                        ui.label(RichText::new("days").color(MUTED()));
                    }
                });
            });
        });
    }
}

/// How many versions are kept, with quick choices.
fn versions_to_keep(ed: &mut Editor, ui: &mut egui::Ui) {
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::HISTORY, "Versions to keep");
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for (label, v) in [
                ("Latest", &mut ed.retention.last),
                ("One per hour", &mut ed.retention.hourly),
                ("One per day", &mut ed.retention.daily),
                ("One per week", &mut ed.retention.weekly),
                ("One per month", &mut ed.retention.monthly),
                ("One per year", &mut ed.retention.yearly),
            ] {
                egui::Frame::new()
                    .fill(style::FIELD())
                    .corner_radius(10)
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(96.0);
                            style::caption(ui, label);
                            ui.add(
                                egui::DragValue::new(v)
                                    .range(0..=999)
                                    .speed(0.2)
                                    .custom_formatter(|n, _| {
                                        if n == 0.0 { "–".into() } else { format!("{n}") }
                                    }),
                            );
                        });
                    });
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (text, r) in [
                (
                    "A week",
                    Retention {
                        daily: 7,
                        ..Default::default()
                    },
                ),
                (
                    "A month",
                    Retention {
                        daily: 7,
                        weekly: 4,
                        ..Default::default()
                    },
                ),
                (
                    "A year",
                    Retention {
                        last: 10,
                        daily: 7,
                        weekly: 4,
                        monthly: 12,
                        ..Default::default()
                    },
                ),
                (
                    "Years",
                    Retention {
                        daily: 7,
                        weekly: 4,
                        monthly: 12,
                        yearly: 10,
                        ..Default::default()
                    },
                ),
                ("Every version", Retention::default()),
            ] {
                if ui
                    .add(egui::Button::new(text).selected(ed.retention == r))
                    .clicked()
                {
                    ed.retention = r;
                }
            }
        });
        ui.label(RichText::new(format!("This job {}.", versions_words(ed.retention))).color(MUTED()));
    });
}

/// Free and total bytes where the backup goes. Looked up on another thread
/// and at most every few seconds: asking a network share, or every drive,
/// on each frame made the window hang.
type Answer = Arc<Mutex<Option<(String, Option<(u64, u64)>)>>>;

#[derive(Default)]
struct Space {
    path: String,
    asked: Option<Instant>,
    /// The path last answered for, and its answer.
    got: Answer,
    busy: Arc<AtomicBool>,
}

impl Space {
    fn get(&mut self, path: &str, ctx: &egui::Context) -> Option<(u64, u64)> {
        let p = path.trim();
        if p != self.path {
            self.path = p.to_string();
            self.asked = None;
        }
        let stale = self.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(10));
        if stale && p.len() >= 2 && !self.busy.swap(true, Ordering::AcqRel) {
            self.asked = Some(Instant::now());
            let (got, busy, p, ctx) = (self.got.clone(), self.busy.clone(), p.to_string(), ctx.clone());
            std::thread::spawn(move || {
                let r = btu_scan::drives::space(&btu_jobs::volume::resolve_or_raw(&p));
                *got.lock().expect("space lock") = Some((p, r));
                busy.store(false, Ordering::Release);
                ctx.request_repaint();
            });
        }
        match &*self.got.lock().expect("space lock") {
            Some((q, r)) if *q == self.path => *r,
            _ => None,
        }
    }
}

/// Compression, checks after each run, and open/locked files (VSS).
fn options(ed: &mut Editor, elevated: bool, ui: &mut egui::Ui) {
    if ed.sel.sources.iter().any(|s| btu_jobs::vdisk::is_virtual(s)) {
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::DISC, "Virtual disks");
            style::switch_row(ui, &mut ed.hyperv, icon::SHIELD, "Hyper-V clean copy");
        });
        ui.add_space(10.0);
    }
    if !ed.kind.checked() {
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::DONE, "Check the copies");
            style::switch_row(
                ui,
                &mut ed.check_copies,
                icon::EYE,
                "Read each copied file back and compare it with the original",
            );
        });
        return;
    }
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::BOX, "Compression");
        let mut comp = ed.compression.unwrap_or(Compression::DEFAULT);
        if style::segmented(
            ui,
            &mut comp,
            &[
                (Compression::None, icon::CLOSE, "None"),
                (Compression::Fast, icon::FORWARD, "Fast"),
                (Compression::Balanced, icon::SLIDERS, "Balanced"),
                (Compression::Max, icon::BOX, "Max"),
            ],
        ) {
            ed.compression = Some(comp);
        }
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::DONE, "Check after each run");
        ui.label(
            RichText::new("They run in this order, after the backup. The status line names the one running.")
                .size(11.5)
                .color(MUTED()),
        );
        ui.add_space(4.0);
        // What a check does, under its switch.
        let explain = |ui: &mut egui::Ui, text: &str| {
            ui.horizontal(|ui| {
                ui.add_space(44.0);
                ui.add(egui::Label::new(RichText::new(text).size(11.5).color(MUTED())).wrap());
            });
            ui.add_space(4.0);
        };
        let partition = ed.kind == Kind::Partition;
        style::switch_row(ui, &mut ed.compare_source, "", "Compare with source");
        explain(
            ui,
            if partition {
                "Reads the disks again and compares them with what was just stored, and reads the new blocks back \
                 from the backup file. Takes about as long as the backup."
            } else {
                "Reads every file back from the backup and compares it with the source. Takes about as long as the \
                 backup."
            },
        );
        if !partition {
            ui.horizontal(|ui| {
                let mut on = ed.test_restore > 0;
                if style::switch_row(ui, &mut on, "", "Test restore").changed() {
                    ed.test_restore = if on { 20 } else { 0 };
                }
                ui.add_enabled_ui(on, |ui| {
                    ui.add(egui::DragValue::new(&mut ed.test_restore).range(0..=10_000));
                    ui.label(RichText::new("files").color(MUTED()));
                });
            });
            explain(
                ui,
                if ed.compare_source {
                    "Restores files picked at random and compares them with the source. Skipped while Compare with \
                     source is on: that checks every file."
                } else {
                    "Restores files picked at random and compares them with the source."
                },
            );
        }
        style::switch_row(ui, &mut ed.verify, "", "Quick check");
        explain(
            ui,
            if partition {
                "Checks every backup's block map in the file reads and nothing it needs is missing. Takes seconds."
            } else {
                "Checks every snapshot's data is in the backup. Takes seconds."
            },
        );
        ui.horizontal(|ui| {
            let mut on = ed.full_verify_days > 0;
            if style::switch_row(ui, &mut on, "", "Full check").changed() {
                ed.full_verify_days = if on { 30 } else { 0 };
            }
            ui.add_enabled_ui(on, |ui| {
                ui.label(RichText::new("every").color(MUTED()));
                ui.add(egui::DragValue::new(&mut ed.full_verify_days).range(0..=3650));
                ui.label(RichText::new("days").color(MUTED()));
            });
        });
        explain(
            ui,
            "Reads back and re-checks every stored block of every backup kept, so it takes as long as reading the \
             whole backup file. Runs in place of the quick check when it is due, and on the first run.",
        );
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::KEY, "Volume Shadow Copy (VSS)");
        if ed.kind == Kind::Partition {
            ed.vss = Vss::Require;
            // FAT volumes (EFI System) can't be shadow copied: they are read live.
            let live_one = ed
                .selected_partitions()
                .into_iter()
                .find(|p| btu_jobs::runner::PartitionSource::live(Some(p)))
                .cloned();
            let live = live_one.is_some();
            ui.horizontal(|ui| {
                if live {
                    let fs = live_one
                        .as_ref()
                        .map(|p| p.filesystem.clone())
                        .filter(|f| !f.is_empty())
                        .unwrap_or_else(|| "this filesystem".into());
                    style::badge(
                        ui,
                        &style::label(icon::WARNING, &format!("Not supported on {fs}")),
                        Color32::WHITE,
                        Color32::from_rgb(130, 88, 22),
                    );
                    style::badge(ui, "Live read", MUTED(), SURFACE2());
                } else {
                    style::badge(
                        ui,
                        &style::label(icon::SHIELD, "Required (always on)"),
                        Color32::WHITE,
                        Color32::from_rgb(28, 92, 54),
                    );
                }
                if !elevated {
                    style::badge(
                        ui,
                        &style::label(icon::WARNING, "Needs administrator rights to run"),
                        Color32::WHITE,
                        Color32::from_rgb(130, 88, 22),
                    );
                }
            });
        } else {
            style::segmented(
                ui,
                &mut ed.vss,
                &[
                    (Vss::Auto, icon::SHIELD, "Shadow copy when possible"),
                    (Vss::Require, icon::SHIELD, "Always shadow copy"),
                    (Vss::Off, icon::CLOSE, "Never"),
                ],
            );
        }
    });
}

/// Partition picker for full partition jobs: one panel per physical disk,
/// with a to-scale map of its partitions above their rows.
fn pick_partition(ed: &mut Editor, ui: &mut egui::Ui) {
    ed.load_disks();
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            style::title(ui, icon::DISC, "Partitions and disks to back up");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if style::button(ui, icon::REFRESH, "Refresh").clicked() {
                    ed.partitions = partitions::list();
                    ed.disks.clear();
                }
                if !ed.sel.sources.is_empty()
                    && style::button(ui, icon::BLOCK, "Edit exclusions").clicked()
                {
                    ed.section = Section::Skip;
                }
            });
        });
        ui.add_space(6.0);

        let whole = ed.whole_disks();
        let picked: Vec<String> = ed.selected_partitions().iter().map(|p| p.root.to_ascii_lowercase()).collect();
        let is_sel = |p: &Partition| picked.contains(&p.root.to_ascii_lowercase());
        let mut pick: Option<String> = None;
        let mut pick_disk: Option<u32> = None;

        // Disks in order, then volumes on no physical disk.
        let mut groups: Vec<(Option<u32>, Vec<&Partition>)> = Vec::new();
        // Volumes that can't be imaged stay out, unless an older job picked one.
        for p in ed.partitions.iter().filter(|p| p.can_image() || is_sel(p)) {
            match groups.iter_mut().find(|(d, _)| *d == p.disk_number) {
                Some((_, v)) => v.push(p),
                None => groups.push((p.disk_number, vec![p])),
            }
        }
        groups.sort_by_key(|(d, _)| d.unwrap_or(u32::MAX));

        for (num, parts) in &groups {
            let disk = num.and_then(|n| ed.disks.iter().find(|d| d.number == n));
            egui::Frame::new()
                .fill(style::BG())
                .stroke(Stroke::new(1.0, style::BORDER()))
                .corner_radius(12)
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let whole_on = num.filter(|n| ed.disk_id(*n).is_some()).map(|n| whole.contains(&n));
                    if disk_header(ui, *num, disk, parts, whole_on) {
                        pick_disk = *num;
                    }
                    if let Some(n) = num {
                        ui.add_space(8.0);
                        let total = disk
                            .map(|d| d.size)
                            .filter(|&s| s > 0)
                            .unwrap_or_else(|| {
                                parts.iter().map(|p| p.offset + p.size).max().unwrap_or(0)
                            });
                        if let Some(r) = disk_map(ui, *n, total, parts, &is_sel) {
                            pick = Some(r);
                        }
                    }
                    ui.add_space(8.0);
                    for p in parts {
                        if partition_row(ui, p, is_sel(p)).clicked() {
                            pick = Some(p.root.clone());
                        }
                        ui.add_space(6.0);
                    }
                });
            ui.add_space(10.0);
        }

        // Virtual disks: .vhd/.vhdx files, read from a shadow copy.
        for f in btu_jobs::vdisk::disk_files(&ed.sel.sources) {
            if !ed.vdisks.iter().any(|v| v.eq_ignore_ascii_case(&f)) {
                ed.vdisks.push(f);
            }
        }
        let mut vpick: Option<(String, String, Vec<String>)> = None;
        let mut vwhole: Option<String> = None;
        let mut vdrop: Option<String> = None;
        for file in ed.vdisks.clone() {
            let whole_on = ed.sel.sources.iter().any(|s| s.eq_ignore_ascii_case(&file));
            let picked: Vec<String> = ed
                .sel
                .sources
                .iter()
                .filter_map(|s| btu_jobs::vdisk::split(s))
                .filter(|v| v.file.eq_ignore_ascii_case(&file))
                .filter_map(|v| v.part)
                .collect();
            egui::Frame::new()
                .fill(style::BG())
                .stroke(Stroke::new(1.0, style::BORDER()))
                .corner_radius(12)
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let shown = btu_jobs::vdisk::layout(&file);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(icon::DISC).size(18.0).color(ACCENT()));
                        let name = std::path::Path::new(&file)
                            .file_name()
                            .map_or_else(|| file.clone(), |n| n.to_string_lossy().into_owned());
                        ui.label(RichText::new(name).family(style::semibold()).size(15.0));
                        if let Ok((what, l)) = &shown {
                            ui.label(RichText::new(what).color(MUTED()));
                            ui.label(RichText::new(l.style.to_uppercase()).color(MUTED()));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if style::button(ui, icon::BLOCK, "Remove").clicked() {
                                vdrop = Some(file.clone());
                            }
                            if shown.is_ok() {
                                let t = if whole_on { "Whole disk ✓" } else { "Whole disk" };
                                if style::button(ui, icon::DISC, t).clicked() {
                                    vwhole = Some(file.clone());
                                }
                            }
                        });
                    });
                    ui.label(RichText::new(&file).color(MUTED()).size(12.5));
                    ui.add_space(8.0);
                    match &shown {
                        Ok((_, l)) => {
                            let keys: Vec<String> = l
                                .parts
                                .iter()
                                .filter(|p| matches!(p.place, btu_vdisk::parts::Place::Range { .. }))
                                .map(|p| p.key.clone())
                                .collect();
                            for p in &l.parts {
                                let on = whole_on || picked.iter().any(|k| k.eq_ignore_ascii_case(&p.key));
                                let r = egui::Frame::new()
                                    .fill(if on { ACCENT_BG() } else { SURFACE() })
                                    .stroke(Stroke::new(if on { 2.0 } else { 1.0 }, if on { ACCENT() } else { style::BORDER() }))
                                    .corner_radius(10)
                                    .inner_margin(Margin::same(10))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(RichText::new(btu_jobs::vdisk::part_title(p)).size(14.0));
                                    })
                                    .response
                                    .interact(Sense::click());
                                if r.clicked() {
                                    vpick = Some((file.clone(), p.key.clone(), keys.clone()));
                                }
                                ui.add_space(6.0);
                            }
                            for n in &l.notes {
                                ui.label(RichText::new(n).color(style::AMBER()));
                            }
                        }
                        Err(e) => {
                            ui.label(RichText::new(e).color(style::RED()));
                        }
                    }
                });
            ui.add_space(10.0);
        }
        if style::button(ui, icon::DISC, "Add virtual disk").clicked()
            && let Some(f) = super::folder_dialog::pick_file("Virtual disk", "", ("Virtual disks", "*.vhd;*.vhdx;*.avhdx"))
        {
            let f = f.to_string_lossy().into_owned();
            if !ed.vdisks.iter().any(|v| v.eq_ignore_ascii_case(&f)) {
                ed.vdisks.push(f);
            }
        }
        if let Some((f, k, all)) = vpick {
            ed.toggle_vpart(&f, &k, &all);
        }
        if let Some(f) = vwhole {
            ed.toggle_vdisk(&f);
        }
        if let Some(f) = vdrop {
            ed.vdisks.retain(|v| !v.eq_ignore_ascii_case(&f));
            let mut sources = ed.sel.sources.clone();
            sources.retain(|s| btu_jobs::vdisk::split(s).is_none_or(|v| !v.file.eq_ignore_ascii_case(&f)));
            ed.sel = Selection::new(&sources, &ed.sel.skip);
        }

        if let Some(n) = pick_disk {
            ed.toggle_disk(n);
        }
        if let Some(root) = pick {
            ed.toggle_partition(&root);
            ed.details.folder = Some(root.clone());
            ed.tree.selected = Some(root);
        }
    });
}

/// `Disk 0  Samsung SSD 980  [953.9 GiB] [NVMe] [GPT]  [Whole disk]`.
/// `whole`: whether the disk is backed up whole (`None`: it can't be).
/// Returns true when "Whole disk" was clicked.
fn disk_header(
    ui: &mut egui::Ui,
    num: Option<u32>,
    disk: Option<&partitions::Disk>,
    parts: &[&Partition],
    whole: Option<bool>,
) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon::DRIVE).size(20.0).color(ACCENT()));
        let name = match num {
            Some(n) => format!("Disk {n}"),
            None => "Other volumes".to_string(),
        };
        ui.label(RichText::new(name).family(style::semibold()).size(16.5));
        if let Some(d) = disk {
            if !d.model.is_empty() {
                ui.label(RichText::new(&d.model).size(14.0).color(MUTED()));
            }
            if d.size > 0 {
                style::badge(ui, &btu_scan::human_bytes(d.size), style::ON_TINT(), SURFACE2());
            }
            if !d.bus.is_empty() {
                style::badge(ui, &d.bus, MUTED(), SURFACE2());
            }
        }
        if num.is_some()
            && let Some(s) = parts
                .iter()
                .map(|p| p.style)
                .find(|s| *s != partitions::Style::Unknown)
            {
                style::badge(ui, s.label(), MUTED(), SURFACE2());
            }
        if disk.is_some_and(|d| d.removable) {
            style::badge(ui, "Removable", MUTED(), SURFACE2());
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(on) = whole {
                let b = egui::Button::new(style::label(if on { icon::CHECK } else { icon::DRIVE }, "Whole disk"))
                    .selected(on);
                if ui.add(b).clicked() {
                    clicked = true;
                }
                ui.add_space(8.0);
            }
            let n = parts.len();
            let noun = if num.is_some() { "partition" } else { "volume" };
            ui.label(
                RichText::new(format!("{n} {noun}{}", if n == 1 { "" } else { "s" }))
                    .size(12.0)
                    .color(MUTED()),
            );
        });
    });
    clicked
}

/// To-scale strip of a disk's partitions; hatched gaps are unallocated.
/// Returns the root of a clicked partition.
fn disk_map(
    ui: &mut egui::Ui,
    disk: u32,
    total: u64,
    parts: &[&Partition],
    is_sel: &dyn Fn(&Partition) -> bool,
) -> Option<String> {
    if total == 0 {
        return None;
    }
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 30.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6, style::FIELD());
    let mut x = rect.left();
    while x < rect.right() + rect.height() {
        painter.line_segment(
            [egui::pos2(x, rect.bottom()), egui::pos2(x - rect.height(), rect.top())],
            Stroke::new(1.0, SURFACE()),
        );
        x += 7.0;
    }
    // Partitions in disk order with unallocated gaps (over 1% of the disk)
    // between them. Small partitions get a floor width so they stay visible
    // and labelled; the rest of the strip is shared out by size.
    const MIN_PART: f32 = 90.0;
    const MIN_GAP: f32 = 24.0;
    let mut items: Vec<(Option<&Partition>, u64)> = Vec::new();
    let mut cursor = 0u64;
    for p in parts {
        if p.offset > cursor && (p.offset - cursor) * 100 > total {
            items.push((None, p.offset - cursor));
        }
        items.push((Some(*p), p.size));
        cursor = cursor.max(p.offset + p.size);
    }
    if total > cursor && (total - cursor) * 100 > total {
        items.push((None, total - cursor));
    }
    let floor = |it: &(Option<&Partition>, u64)| if it.0.is_some() { MIN_PART } else { MIN_GAP };
    // Items whose share falls under the floor take the floor; the rest split
    // what is left by size.
    let mut fixed = vec![false; items.len()];
    loop {
        let fixed_w: f32 = items.iter().zip(&fixed).filter(|(_, f)| **f).map(|(it, _)| floor(it)).sum();
        let free_weight: u64 = items.iter().zip(&fixed).filter(|(_, f)| !**f).map(|(it, _)| it.1).sum::<u64>().max(1);
        let room = (width - fixed_w).max(0.0);
        let mut changed = false;
        for (i, it) in items.iter().enumerate() {
            if !fixed[i] && room * (it.1 as f32 / free_weight as f32) < floor(it) {
                fixed[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let fixed_w: f32 = items.iter().zip(&fixed).filter(|(_, f)| **f).map(|(it, _)| floor(it)).sum();
    let free_weight: u64 = items.iter().zip(&fixed).filter(|(_, f)| !**f).map(|(it, _)| it.1).sum::<u64>().max(1);
    let room = (width - fixed_w).max(0.0);
    let mut x = rect.left();
    let mut clicked = None;
    for (i, it) in items.iter().enumerate() {
        let w = if fixed[i] {
            floor(it)
        } else {
            room * (it.1 as f32 / free_weight as f32)
        };
        let x0 = x;
        x += w;
        let Some(p) = it.0 else { continue };
        let seg = egui::Rect::from_min_size(egui::pos2(x0, rect.top()), egui::vec2(w, rect.height()))
            .intersect(rect)
            .shrink2(egui::vec2(1.0, 0.0));
        let id = ui.scope_id().with(("disk-map", disk, &p.root));
        let resp = ui.interact(seg, id, Sense::click());
        let sel = is_sel(p);
        let fill = if sel {
            ACCENT_BG()
        } else if resp.hovered() {
            style::HOVER()
        } else {
            SURFACE2()
        };
        painter.rect_filled(seg, 5, fill);
        if let (Some(u), true) = (p.used(), p.size > 0) {
            let frac = (u as f32 / p.size as f32).clamp(0.0, 1.0);
            let mut bar = seg.shrink(3.0);
            bar.set_top(bar.bottom() - 3.0);
            bar.set_width(bar.width() * frac);
            painter.rect_filled(bar, 1, if frac > 0.9 { RED() } else { ACCENT() });
        }
        painter.rect_stroke(
            seg,
            5,
            Stroke::new(
                if sel { 2.0 } else { 1.0 },
                if sel { ACCENT() } else { style::BORDER() },
            ),
            egui::StrokeKind::Inside,
        );
        let label = p.name();
        let galley = painter.layout_no_wrap(
            label.clone(),
            egui::FontId::proportional(11.5),
            if sel { style::ON_TINT() } else { style::TEXT() },
        );
        if galley.size().x + 12.0 < seg.width() {
            painter.galley(
                egui::pos2(seg.left() + 6.0, seg.center().y - galley.size().y / 2.0 - 1.0),
                galley,
                Color32::WHITE,
            );
        }
        let resp = resp.on_hover_text(format!("{label} · {}", btu_scan::human_bytes(p.size)));
        if resp.clicked() {
            clicked = Some(p.root.clone());
        }
    }
    clicked
}

/// One partition: name, badges, VSS state and a used-space bar.
fn partition_row(ui: &mut egui::Ui, p: &Partition, is_sel: bool) -> egui::Response {
    let used = p.used().unwrap_or(0);
    let frac = if p.size > 0 {
        used as f32 / p.size as f32
    } else {
        0.0
    };
    let resp = egui::Frame::new()
        .fill(if is_sel { ACCENT_BG() } else { SURFACE() })
        .stroke(Stroke::new(
            if is_sel { 2.0 } else { 1.0 },
            if is_sel { ACCENT() } else { style::BORDER() },
        ))
        .corner_radius(10)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::DISC).size(18.0).color(if is_sel {
                    style::ON_TINT()
                } else {
                    ACCENT()
                }));
                ui.label(RichText::new(p.name()).family(style::semibold()).size(15.0));
                let name = if !p.label.is_empty() {
                    p.label.as_str()
                } else if p.lettered() {
                    p.kind.as_str()
                } else {
                    ""
                };
                if !name.is_empty() {
                    ui.label(RichText::new(name).size(13.5));
                }
                if p.lettered() && p.role != partitions::Role::Data {
                    style::badge(ui, p.role.label(), MUTED(), SURFACE2());
                }
                if !p.filesystem.is_empty() {
                    style::badge(ui, &p.filesystem, MUTED(), SURFACE2());
                }
                if let Some(n) = p.partition_number {
                    style::badge(ui, &format!("Part {n}"), MUTED(), SURFACE2());
                }
                if p.is_system {
                    style::badge(ui, "System", Color32::WHITE, Color32::from_rgb(56, 80, 128));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if p.vss_supported {
                        style::badge(
                            ui,
                            &style::label(icon::SHIELD, "VSS ready"),
                            Color32::WHITE,
                            Color32::from_rgb(28, 92, 54),
                        );
                    } else if p.can_image() {
                        style::badge(
                            ui,
                            &style::label(icon::WARNING, "No VSS · live read"),
                            Color32::WHITE,
                            Color32::from_rgb(130, 88, 22),
                        );
                    } else {
                        style::badge(
                            ui,
                            &style::label(icon::ERROR, "Can't image"),
                            style::ON_TINT(),
                            style::RED_BG(),
                        );
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                style::bar(ui, 240.0, frac, if frac > 0.9 { RED() } else { ACCENT() });
                let space = match (p.free, p.total) {
                    (Some(f), Some(t)) => format!(
                        "{} used · {} free of {}",
                        btu_scan::human_bytes(t.saturating_sub(f)),
                        btu_scan::human_bytes(f),
                        btu_scan::human_bytes(t)
                    ),
                    _ => btu_scan::human_bytes(p.size),
                };
                ui.label(RichText::new(space).size(11.5).color(MUTED()));
            });
        })
        .response
        .interact(Sense::click());
    if resp.hovered() && !is_sel {
        ui.painter()
            .rect_stroke(resp.rect, 10, Stroke::new(1.0, MUTED()), egui::StrokeKind::Inside);
    }
    resp
}

/// The tree, with what is in and what is left out underneath.
/// How many bare repositories (`name.git` folders) `dir` holds.
fn count_git_repos(dir: &str) -> Result<usize, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{dir}: {e}"))?;
    Ok(rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_string_lossy().to_ascii_lowercase().ends_with(".git"))
        .count())
}

/// A git job's sources: a git server folder, GitHub, or both.
fn git_sources(ed: &mut Editor, pick: &mut Option<picker::Picker>, ui: &mut egui::Ui) {
    let mut server = ed.sel.sources.iter().find(|s| !btu_git::is_github(s)).cloned().unwrap_or_default();
    let mut github = ed.sel.sources.iter().any(|s| btu_git::is_github(s));
    let before = (server.clone(), github);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::FOLDER, "Git server folder");
        ui.label(
            RichText::new(
                "A folder of bare repositories (name.git folders), such as the one a git server serves over SSH. Leave it empty to back up GitHub only.",
            )
            .color(MUTED()),
        );
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut server)
                    .desired_width(460.0)
                    .margin(Margin::symmetric(8, 5)),
            );
            picker::button(pick, ui, PickTarget::GitServer, &server);
        });
        if let Some(p) = picker::inline(pick, ui, PickTarget::GitServer) {
            server = p;
        }
        let dir = server.trim().to_string();
        if !dir.is_empty() {
            if ed.git_count.as_ref().is_none_or(|(d, _)| *d != dir) {
                ed.git_count = Some((dir.clone(), count_git_repos(&dir)));
            }
            if let Some((_, found)) = &ed.git_count {
                ui.horizontal(|ui| match found {
                    Ok(0) => {
                        ui.colored_label(style::AMBER(), style::label(icon::WARNING, "No repositories (name.git folders) in it"));
                    }
                    Ok(n) => {
                        ui.colored_label(
                            style::GREEN(),
                            style::label(icon::CHECK, &format!("{n} {}", if *n == 1 { "repository" } else { "repositories" })),
                        );
                    }
                    Err(e) => {
                        ui.colored_label(RED(), style::label(icon::WARNING, e));
                    }
                });
            }
            ui.add_space(4.0);
            style::switch_row(
                ui,
                &mut ed.git_loose,
                icon::BOX,
                &format!("Also copy its {} folder, as it is", btu_git::LOOSE_DIR),
            );
        }
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::CODE, "GitHub");
        style::switch_row(ui, &mut github, icon::LINK, "Every GitHub repository you own");
        ui.label(
            RichText::new(
                "Read with the GitHub CLI (gh), signed in for the Windows account the run uses (gh auth login). Repositories that haven't changed are checked without downloading them.",
            )
            .color(MUTED()),
        );
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::INFO, "What each backup holds");
        for line in [
            "A dated folder in the destination per run, with only what changed since its last backup.",
            "Per repository: a zip of the default branch's latest commit, and a bundle of every branch, tag and commit (git clone x.bundle restores it).",
            "The server folder's own files (scripts, notes) in _server-scripts.zip.",
            "manifest.csv (every repository and which folder holds its copy), size-report.txt (where the space goes) and SHA256SUMS.txt (checked after each run, and by Check on the Destinations page).",
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("•").color(MUTED()));
                ui.label(line);
            });
        }
    });
    if (server.clone(), github) != before {
        let mut sources = Vec::new();
        if !server.trim().is_empty() {
            sources.push(server.trim().to_string());
        }
        if github {
            sources.push(btu_git::GITHUB.to_string());
        }
        ed.sel = Selection::new(&sources, &[]);
    }
}

fn what_to_back_up(ed: &mut Editor, pick: &mut Option<picker::Picker>, ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        legend(ui, files::Mark::On, "Backed up");
        legend(ui, files::Mark::Partial, "Partly");
        legend(ui, files::Mark::Off, "Excluded");
        if !ed.kind_many_sources() {
            style::badge(ui, "One folder", style::ON_TINT(), ACCENT_BG());
        }
        ui.add_space(8.0);
        total_label(ui, &ed.sizer);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if style::button(ui, icon::REFRESH, "Refresh").clicked() {
                ed.tree.refresh();
            }
            style::switch_row(ui, &mut ed.tree.show_files, icon::FILE, "Show files");
            picker_button(ui, pick, PickTarget::JobSource, "Add a folder");
        });
    });
    ui.horizontal(|ui| {
        let here = ed.tree.selected.clone().or_else(|| ed.sel.sources.first().cloned());
        super::sizes::controls(ui, here.as_deref());
    });
    if let Some(p) = picker::inline(pick, ui, PickTarget::JobSource) {
        ed.tick(&p, true);
        ed.tree.reveal(&ed.sel);
    }
    ui.add_space(2.0);

    // What is ticked, and what is left out, under the tree.
    let mut actions: Vec<Action> = Vec::new();
    egui::Panel::bottom("selection_summary")
        .resizable(true)
        .default_size(170.0)
        .min_size(90.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("selection_summary_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    if ed.sel.sources.is_empty() {
                        ui.colored_label(
                            style::AMBER(),
                            style::label(icon::WARNING, "Nothing ticked yet"),
                        );
                    }
                    for s in &ed.sel.sources {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::CHECK).color(style::GREEN()));
                            ui.label(RichText::new(icon::FOLDER).color(ACCENT()));
                            ui.label(RichText::new(s));
                            if style::icon_button(ui, icon::CLOSE, "Untick").clicked() {
                                actions.push(Action::Set(s.clone(), false));
                            }
                        });
                    }
                    for k in &ed.sel.skip {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::BLOCK).color(style::AMBER()));
                            ui.label(RichText::new(k).color(MUTED()));
                            if style::icon_button(ui, icon::UNDO, "Back it up again").clicked() {
                                actions.push(Action::Set(k.clone(), true));
                            }
                        });
                    }
                });
        });
    // The files of the folder picked in the tree.
    let mut det = std::mem::take(&mut ed.details);
    det.compare = ed.compare_roots();
    let mut opened = None;
    let mut news = Vec::new();
    egui::Panel::right("file_details")
        .resizable(true)
        .default_size((ui.available_width() * 0.55).clamp(520.0, 1100.0))
        .min_size(300.0)
        .show(ui, |ui| {
            let named = ed.sel.skip.clone();
            let state = |p: &str| ed.new_state(p);
            let virt = det.folder.as_deref().is_some_and(btu_jobs::vdisk::is_virtual);
            let ctx = details::Ctx {
                status: &|p, d, s| ed.status(p, d, s),
                new_state: if virt { None } else { Some(&state) },
                named: &named,
            };
            let (acts, open, n) = det.show(ui, &ctx);
            actions.extend(acts);
            opened = open;
            news = n;
        });
    ed.details = det;
    for details::NewAct(folder, files, folders) in news {
        if let Err(e) = btu_jobs::options::set_new_items(&mut ed.new_items, &folder, files, folders) {
            ed.error = Some(e);
        }
    }
    if let Some(o) = opened {
        ed.tree.reveal_path(&o);
        ed.tree.set_open(&o, true);
        ed.tree.selected = Some(o);
    }
    let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let rect = ui.available_rect_before_wrap();
    let before = ed.tree.selected.clone();
    actions.extend(ed.tree.show(ui, &ed.sel, false));
    if ed.tree.selected != before {
        ed.details.folder = ed.tree.selected.clone();
        ed.details.picked = None;
    }
    for Action::Set(p, on) in actions {
        ed.tick(&p, on);
    }
    if hovering {
        let r = rect.shrink(6.0);
        ui.painter().rect(
            r,
            10,
            ACCENT().gamma_multiply(0.18),
            Stroke::new(2.0, ACCENT()),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            style::label(icon::DOWN, "Drop to back up"),
            egui::FontId::new(22.0, style::semibold()),
            Color32::WHITE,
        );
    }
}

/// "12,345 files, 4.2 GB" and whether it is still counting.
/// "2 folders", "4 files", "1 folder, 3 files".
fn count_sources(folders: usize, files: usize) -> String {
    let n = |k: usize, one: &str, many: &str| if k == 1 { format!("1 {one}") } else { format!("{k} {many}") };
    match (folders, files) {
        (d, 0) => n(d, "folder", "folders"),
        (0, f) => n(f, "file", "files"),
        (d, f) => format!("{}, {}", n(d, "folder", "folders"), n(f, "file", "files")),
    }
}

fn total_label(ui: &mut egui::Ui, s: &sizer::Sizer) {
    let c = s.count();
    let text = format!(
        "{} files, {}",
        details::group(c.files),
        btu_scan::human_bytes(c.bytes)
    );
    let r = ui.label(RichText::new(style::label(icon::DRIVE, &text)).family(style::semibold()));
    if !c.done {
        super::busy_marker(ui);
        ui.label(RichText::new("counting").size(11.5).color(MUTED()));
    }
    let mut tip = format!("Backed up: {} files, {} bytes", details::group(c.files), details::group(c.bytes));
    if c.left_files > 0 {
        tip.push_str(&format!(
            "\nLeft out by rules: {} files, {}",
            details::group(c.left_files),
            btu_scan::human_bytes(c.left_bytes)
        ));
    }
    if c.unreadable > 0 {
        tip.push_str(&format!("\n{} folders could not be read", c.unreadable));
    }
    r.on_hover_text(tip);
}

/// A tick box drawn as in the tree, with what it means.
fn legend(ui: &mut egui::Ui, m: files::Mark, text: &str) {
    files::mark(ui, m);
    ui.label(RichText::new(text).color(MUTED()).size(12.0));
    ui.add_space(6.0);
}

fn picker_button(
    ui: &mut egui::Ui,
    slot: &mut Option<picker::Picker>,
    target: PickTarget,
    text: &str,
) {
    if ui
        .add(egui::Button::new(style::label(icon::ADD, text)))
        .clicked()
    {
        *slot = picker::Picker::native(target, "");
    }
}

/// Validate and save the job in the open editor.
pub fn save_editor(app: &mut App) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let job = ed.build()?;
    if job.kind == Kind::Partition
        && let Some(p) = ed.selected_partitions().into_iter().find(|p| !p.can_image()) {
            return Err(format!("{} can't be backed up as a partition", p.name()));
        }
    let original = ed.saved.as_ref().map(|j| j.name.clone());
    let clash = app
        .cfg
        .jobs
        .iter()
        .any(|j| j.name.eq_ignore_ascii_case(&job.name) && Some(&j.name) != original.as_ref());
    if clash {
        return Err(format!("there is already a job called '{}'", job.name));
    }
    app.cfg.check_destination(&job, original.as_deref())?;
    // A renamed plain-folder job keeps its versions: they carry its name.
    let retag = ed.saved.as_ref().filter(|old| {
        old.name != job.name
            && old.kind == Kind::Folders
            && job.kind == Kind::Folders
            && btu_jobs::fsutil::same(
                std::path::Path::new(&old.destination),
                std::path::Path::new(&job.destination),
            )
    });
    let retag = retag.map(|old| old.name.clone());
    let sets = ed.shared_sets.clone();
    let mut cfg = app.cfg.clone();
    if let Some(sets) = &sets {
        // Jobs using a set that was deleted or renamed here follow it.
        for j in cfg.jobs.iter_mut() {
            if let Some(n) = &j.shared_options
                && !sets.iter().any(|s| &s.name == n)
            {
                let renamed = ed
                    .shared_saved
                    .iter()
                    .position(|s| &s.name == n)
                    .and_then(|i| sets.get(i).filter(|s| !ed.shared_saved.iter().any(|o| o.name == s.name)));
                match renamed {
                    Some(s) => j.shared_options = Some(s.name.clone()),
                    None => {
                        if let Some(old) = ed.shared_saved.iter().find(|s| &s.name == n) {
                            j.options = old.options;
                        }
                        j.shared_options = None;
                    }
                }
            }
        }
        cfg.shared = sets.clone();
    }
    match original.as_ref().and_then(|o| cfg.jobs.iter().position(|j| &j.name == o)) {
        Some(i) => cfg.jobs[i] = job.clone(),
        None => cfg.jobs.push(job.clone()),
    }
    app.store.save(&cfg)?;
    app.cfg = cfg;
    if let Some(old) = original.as_deref()
        && old != job.name
        && let Err(e) = app.store.rename_runs(old, &job.name)
    {
        app.toast(format!("The run history stayed with the old name: {e}"), false);
    }
    // Fewer runs to keep: the history is cut now.
    for j in &app.cfg.jobs {
        let keep = j.options_in(&app.cfg).keep_runs as usize;
        if app.store.runs(&j.name).len() > keep {
            let _ = app.store.trim_runs(&j.name, keep);
        }
    }
    let mut msg = format!("Saved job '{}'", job.name);
    let mut ok = true;
    if let Some(old) = retag {
        let (_, errors) =
            btu_jobs::folders::retag(std::path::Path::new(&job.destination), &old, &job.name);
        if let Some(e) = errors.first() {
            msg.push_str(&format!("; {} versions keep the name '{old}': {e}", errors.len()));
            ok = false;
        }
    }
    app.toast(msg.clone(), ok);
    let sets = app.cfg.shared.clone();
    if let Some(ed) = app.editor.as_mut() {
        ed.saved = Some(job);
        ed.error = None;
        ed.shared_sets = Some(sets.clone());
        ed.shared_saved = sets;
        ed.history = None;
    }
    Ok(msg)
}

/// Remove the job open in the editor (not its backups).
pub fn delete_job(app: &mut App) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let name = ed
        .saved
        .as_ref()
        .map(|j| j.name.clone())
        .ok_or("this is a new job; nothing to delete")?;
    app.cfg.jobs.retain(|j| j.name != name);
    app.store.save(&app.cfg)?;
    let _ = app.store.trim_runs(&name, 0);
    let msg = format!("Removed job '{name}'");
    app.toast(msg.clone(), true);
    app.editor = None;
    Ok(msg)
}

impl Editor {
    /// Set fields from JSON (the API's `editor_set`). Unknown keys are errors.
    pub fn apply(&mut self, v: &serde_json::Value) -> Result<(), String> {
        let obj = v.as_object().ok_or("expected an object of fields")?;
        let s = |v: &serde_json::Value| -> Result<String, String> {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{v} is not text"))
        };
        let list = |v: &serde_json::Value| -> Result<Vec<String>, String> {
            match v {
                serde_json::Value::Array(a) => a.iter().map(s).collect(),
                serde_json::Value::String(t) if t.is_empty() => Ok(Vec::new()),
                other => Ok(vec![s(other)?]),
            }
        };
        let n = |v: &serde_json::Value| -> Result<u32, String> {
            v.as_u64()
                .map(|x| x as u32)
                .ok_or_else(|| format!("{v} is not a number"))
        };
        let b = |v: &serde_json::Value| -> Result<bool, String> {
            v.as_bool().ok_or_else(|| format!("{v} is not true/false"))
        };
        // Apply `kind` first so explicit fields in the same call override kind defaults.
        if let Some(v) = obj.get("kind") {
            let k = Kind::parse(&s(v)?).ok_or(
                "kind is versioned, folders, mirror, update, sync, partition or git",
            )?;
            self.set_kind(k);
        }
        for (k, v) in obj {
            match k.as_str() {
                "kind" => {}
                "name" => self.name = s(v)?,
                "sources" => self.sel = Selection::new(&list(v)?, &self.sel.skip),
                "hyperv" => self.hyperv = b(v)?,
                "git_loose" => self.git_loose = b(v)?,
                "vdisks" => self.vdisks = list(v)?,
                "skip" => self.sel = Selection::new(&self.sel.sources, &list(v)?),
                "skip_types" => {
                    let types: Vec<String> = list(v)?
                        .iter()
                        .flat_map(|t| t.split([' ', ',', ';']).map(str::to_owned).collect::<Vec<_>>())
                        .collect();
                    self.skip = skip::Edit::new(&[], &self.skip.rules(), self.skip.max_size());
                    for t in types {
                        self.skip.add_type(&t);
                    }
                }
                "destination" => self.destination = s(v)?,
                "exclude" => {
                    self.skip =
                        skip::Edit::new(&self.skip.types, &list(v)?, self.skip.max_size())
                }
                "max_size" => {
                    let t = s(v)?;
                    let size = match t.trim() {
                        "" | "none" => None,
                        x => Some(parse_size(x).ok_or_else(|| format!("can't read size '{x}'"))?),
                    };
                    self.skip = skip::Edit::new(&self.skip.types, &self.skip.rules(), size);
                }
                "schedule" => self.sched = schedule::Edit::new(&Schedule::parse(&s(v)?)?),
                "watch" => self.watch = b(v)?,
                "catch_up" => self.catch_up = b(v)?,
                "skip_on_battery" => self.skip_on_battery = b(v)?,
                "shared_skip" => self.shared_skip = b(v)?,
                "section" => {
                    self.section = Section::parse(&s(v)?)
                        .ok_or("section is type, destination, files, exclusions, schedule, options, rules or history")?
                }
                "keep_last" => self.retention.last = n(v)?,
                "keep_hourly" => self.retention.hourly = n(v)?,
                "keep_daily" => self.retention.daily = n(v)?,
                "keep_weekly" => self.retention.weekly = n(v)?,
                "keep_monthly" => self.retention.monthly = n(v)?,
                "keep_yearly" => self.retention.yearly = n(v)?,
                "keep_deleted" => self.keep_deleted = b(v)?,
                "undo_days" => self.undo_days = n(v)?,
                "conflict" => {
                    self.conflict = Conflict::parse(&s(v)?)
                        .ok_or("conflict is keepboth, newer, source, destination or skip")?
                }
                "only_source" => {
                    let t = s(v)?;
                    self.opts_mut().decisions.only_source = btu_jobs::OnlySource::parse(&t)
                        .ok_or_else(|| format!("only_source is {}", btu_jobs::OnlySource::names()))?
                }
                "only_dest" => {
                    let t = s(v)?;
                    self.opts_mut().decisions.only_dest = btu_jobs::OnlyDest::parse(&t)
                        .ok_or_else(|| format!("only_dest is {}", btu_jobs::OnlyDest::names()))?
                }
                "differ" => {
                    let t = s(v)?;
                    self.opts_mut().decisions.differ = btu_jobs::Differ::parse(&t)
                        .ok_or_else(|| format!("differ is {}", btu_jobs::Differ::names()))?
                }
                "empty_source" => {
                    let t = s(v)?;
                    self.opts_mut().decisions.empty_source = btu_jobs::EmptySource::parse(&t)
                        .ok_or_else(|| format!("empty_source is {}", btu_jobs::EmptySource::names()))?
                }
                "empty_dest" => {
                    let t = s(v)?;
                    self.opts_mut().decisions.empty_dest = btu_jobs::EmptyDest::parse(&t)
                        .ok_or_else(|| format!("empty_dest is {}", btu_jobs::EmptyDest::names()))?
                }
                "sync_deleted" => {
                    let t = s(v)?;
                    self.opts_mut().decisions.sync_deleted = btu_jobs::SyncDeleted::parse(&t)
                        .ok_or_else(|| format!("sync_deleted is {}", btu_jobs::SyncDeleted::names()))?
                }
                "compare_content" => self.opts_mut().compare.content = b(v)?,
                "time_tolerance" => self.opts_mut().compare.tolerance_secs = n(v)?,
                "ignore_dst" => self.opts_mut().compare.ignore_dst = b(v)?,
                "fat_tolerance" => self.opts_mut().compare.fat = b(v)?,
                "copy_attributes" => self.opts_mut().copy.attributes = b(v)?,
                "copy_created" => self.opts_mut().copy.created = b(v)?,
                "copy_permissions" => self.opts_mut().copy.permissions = b(v)?,
                "retries" => self.opts_mut().copy.retries = n(v)?,
                "retry_wait" => self.opts_mut().copy.retry_wait = n(v)?,
                "keep_runs" => self.opts_mut().keep_runs = n(v)?,
                "shared_options" => {
                    let t = s(v)?;
                    self.shared_options = match t.trim() {
                        "" | "none" => None,
                        name => {
                            let sets = self.shared_sets.get_or_insert_with(Vec::new);
                            if !sets.iter().any(|x| x.name == name) {
                                // A new set, starting from the options shown.
                                let options = self.options;
                                sets.push(SharedOptions { name: name.to_string(), options });
                            }
                            Some(name.to_string())
                        }
                    };
                }
                "new_items" => {
                    // {"folder": ..., "files": bool, "folders": bool}
                    let o = v.as_object().ok_or("new_items is {folder, files, folders}")?;
                    let folder = o.get("folder").map(s).transpose()?.ok_or("new_items needs a folder")?;
                    let (cf, cd, _) = self.new_state(&folder);
                    let files = o.get("files").map(b).transpose()?.unwrap_or(cf);
                    let folders = o.get("folders").map(b).transpose()?.unwrap_or(cd);
                    btu_jobs::options::set_new_items(&mut self.new_items, &folder, files, folders)?;
                }
                "compare_filters" => {
                    let o = v.as_object().ok_or("compare_filters is an object")?;
                    let f = &mut self.details.filters;
                    for (k, x) in o {
                        let on = b(x)?;
                        match k.as_str() {
                            "files" => f.files = on,
                            "only_left" => f.only_left = on,
                            "only_right" => f.only_right = on,
                            "both" => f.both = on,
                            "missing" => f.missing = on,
                            other => return Err(format!("unknown filter '{other}'")),
                        }
                    }
                }
                "check_copies" => self.check_copies = b(v)?,
                "folder" => {
                    let f = s(v)?;
                    self.tree.reveal_path(&f);
                    self.tree.set_open(&f, true);
                    self.tree.selected = Some(f.clone());
                    self.details.folder = Some(f);
                    self.details.picked = None;
                }
                "picked" => self.details.picked = Some(s(v)?),
                "show_hidden" => self.details.show_hidden = b(v)?,
                "only_backed_up" => self.details.only_backed_up = b(v)?,
                "filter" => self.details.filter = s(v)?,
                "test_restore" => self.test_restore = n(v)?,
                "verify" => self.verify = b(v)?,
                "compare_source" => self.compare_source = b(v)?,
                "full_verify_days" => self.full_verify_days = n(v)?,
                "compression" => {
                    let c = s(v)?;
                    self.compression = match c.trim() {
                        "" | "default" => None,
                        other => Some(Compression::parse(other).ok_or(
                            "compression is none, fast, balanced, max or default",
                        )?),
                    };
                }
                "full_every" => self.full_every = n(v)?,
                "image_all_sectors" => self.image_all_sectors = b(v)?,
                "split_files" => self.split_files = b(v)?,
                "piece_mb" => self.piece_mb = n(v)?,
                "vss" => {
                    self.vss = Vss::parse(&s(v)?).ok_or("vss is auto, off or require")?
                }
                "enabled" => self.enabled = b(v)?,
                other => return Err(format!("unknown editor field '{other}'")),
            }
        }
        Ok(())
    }

    /// The fields as the API reports them.
    pub fn state(&self) -> serde_json::Value {
        let size = self.sizer.count();
        let mut v = serde_json::json!({
            "name": self.name,
            "original": self.original_name(),
            "section": self.section.as_str(),
            "dirty": self.dirty(),
            "error": self.error,
            "problem": self.build().err(),
            "sources": self.sel.sources,
            "skip": self.sel.skip,
            "skip_types": self.skip.types,
            "exclude": self.skip.rules(),
            "max_size": self.skip.max_size(),
            "schedule": self.sched.build().ok().map(|s| s.to_string()),
            "schedule_words": self.sched.build().ok().map(|s| s.describe()),
            "watch": self.watch,
            "catch_up": self.catch_up,
            "skip_on_battery": self.skip_on_battery,
            "shared_skip": self.shared_skip,
            "verify": self.verify,
            "compare_source": self.compare_source,
            "full_verify_days": self.full_verify_days,
            "test_restore": self.test_restore,
            "compression": self.compression.map(Compression::as_str),
            "full_every": self.full_every,
            "image_all_sectors": self.image_all_sectors,
            "vss": self.vss.as_str(),
            "found_types": self.found.as_ref().map(|f| f.len()),
            "kind": self.kind.as_str(),
            "kind_words": kind_word(self.kind).1,
            "destination": self.destination,
            "retention": {
                "last": self.retention.last,
                "hourly": self.retention.hourly,
                "daily": self.retention.daily,
                "weekly": self.retention.weekly,
                "monthly": self.retention.monthly,
                "yearly": self.retention.yearly,
            },
            "versions_words": versions_words(self.retention),
            "keep_deleted": self.keep_deleted,
            "undo_days": self.undo_days,
            "conflict": self.conflict.as_str(),
            "check_copies": self.check_copies,
            "size": {
                "files": size.files,
                "bytes": size.bytes,
                "left_files": size.left_files,
                "left_bytes": size.left_bytes,
                "done": size.done,
            },
            "folder": self.details.folder,
            "picked": self.details.picked,
        });
        v["git_loose"] = self.git_loose.into();
        v["options"] = serde_json::to_value(self.opts()).unwrap_or_default();
        v["shared_options"] = serde_json::to_value(&self.shared_options).unwrap_or_default();
        v["shared_sets"] = serde_json::to_value(
            self.shared_sets.as_ref().map(|v| v.iter().map(|s| s.name.clone()).collect::<Vec<_>>()),
        )
        .unwrap_or_default();
        v["new_items"] = serde_json::to_value(&self.new_items).unwrap_or_default();
        v["split_files"] = self.split_files.into();
        v["piece_mb"] = self.piece_mb.into();
        v
    }

    /// The files pane's rows, as the API reports them.
    pub fn files_pane(&mut self) -> serde_json::Value {
        let mut det = std::mem::take(&mut self.details);
        det.compare = self.compare_roots();
        let named = self.sel.skip.clone();
        let rows = det.entries(&details::Ctx {
            status: &|p, d, s| self.status(p, d, s),
            new_state: None,
            named: &named,
        });
        self.details = det;
        serde_json::Value::Array(
            rows.into_iter()
                .map(|(e, s, side)| {
                    let (files, folders, own) = self.new_state(&e.full);
                    serde_json::json!({
                        "name": e.name,
                        "path": e.full,
                        "dir": e.dir,
                        "size": e.size,
                        "type": e.type_name(),
                        "modified": e.modified,
                        "attributes": e.attr_words(),
                        "status": s.word(),
                        "where": side.word(),
                        "new_files": files,
                        "new_folders": folders,
                        "new_rule_here": own,
                    })
                })
                .collect(),
        )
    }

    /// Mirror, update and sync with a destination: the source and the
    /// destination (its drive found when named by serial or label), so the
    /// files pane can show both sides.
    pub fn compare_roots(&mut self) -> Option<(String, String)> {
        if !self.has_rules() || self.sel.sources.len() != 1 || self.destination.trim().is_empty() {
            return None;
        }
        let dest = self.destination.trim().to_string();
        let real = if btu_jobs::volume::is_named(&dest) {
            match &self.dest_found {
                Some((d, r, at)) if *d == dest && at.elapsed() < Duration::from_secs(5) => r.clone(),
                _ => {
                    let r = btu_jobs::volume::resolve_or_raw(&dest);
                    self.dest_found = Some((dest.clone(), r.clone(), Instant::now()));
                    r
                }
            }
        } else {
            dest
        };
        Some((self.sel.sources[0].clone(), btu_jobs::selection::norm(&real)))
    }

    /// For a folder: whether new files and new folders are taken there, and
    /// whether that is set on the folder itself.
    pub fn new_state(&self, folder: &str) -> (bool, bool, bool) {
        let (f, d, from) = btu_jobs::options::new_items_state(&self.new_items, folder);
        (f, d, from.is_some_and(|x| btu_jobs::selection::norm(&x).eq_ignore_ascii_case(&btu_jobs::selection::norm(folder))))
    }

    pub fn set_error(&mut self, e: String) {
        self.error = Some(e);
    }

    /// Name of the job being edited (None for a new job).
    pub fn original_name(&self) -> Option<&str> {
        self.saved.as_ref().map(|j| j.name.as_str())
    }

    /// Open or close a folder in the tree (the API's `tree_open`).
    pub fn tree_open(&mut self, path: &str, open: bool) {
        self.tree.set_open(path, open);
    }

    pub fn set_show_files(&mut self, on: bool) {
        self.tree.show_files = on;
    }
}

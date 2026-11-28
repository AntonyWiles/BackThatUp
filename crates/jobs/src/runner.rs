//! Run a job, and the agent loop that runs jobs on schedule and on change.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use btu_core::{Compression, PartitionInfo, Repo, backup, forget, partition, testrestore, verify};

use crate::config::{Job, Kind, PartitionMode, RunRecord, State, Store, Vss};
use crate::watch::Watch;
use crate::{folders, fsutil, mirror, sync};

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What a running job reports as it goes: a status line.
pub type Progress<'a> = &'a mut dyn FnMut(&str);

/// Run one job now and record the result. Returns the record.
pub fn run_job(store: &Store, job: &Job, progress: Progress) -> RunRecord {
    let started = now();
    let (ok, summary, warnings, unreadable) = match run_inner(store, job, progress) {
        Ok(o) => (true, o.summary, o.warnings, o.unreadable),
        Err(e) => (false, e, 0, 0),
    };
    let rec = RunRecord {
        started,
        finished: now(),
        ok,
        summary,
        warnings,
        unreadable,
        sources: job.sources.clone(),
    };
    if let Err(e) = store.record(&job.name, rec.clone()) {
        progress(&format!("could not save run history: {e}"));
    }
    rec
}

static CHILD_EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// A job running in its own process.
struct Running {
    id: u64,
    name: String,
    status: String,
    started: Instant,
    child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
    stopped: bool,
}

static RUNNING: std::sync::Mutex<Vec<Running>> = std::sync::Mutex::new(Vec::new());
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn running_list() -> std::sync::MutexGuard<'static, Vec<Running>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// From now on, `run_job_isolated` runs each job in its own `exe run`
/// process, so one job can be stopped without touching anything else.
pub fn use_child_process(exe: PathBuf) {
    let _ = CHILD_EXE.set(exe);
}

/// Jobs running in child processes of this process: (name, status, elapsed).
pub fn running() -> Vec<(String, String, Duration)> {
    running_list()
        .iter()
        .map(|r| (r.name.clone(), r.status.clone(), r.started.elapsed()))
        .collect()
}

pub fn is_running(name: &str) -> bool {
    running_list().iter().any(|r| r.name == name)
}

/// Kill the process running `name`, and only that. False if it isn't running.
pub fn stop_job(name: &str) -> bool {
    let mut found = false;
    for r in running_list().iter_mut().filter(|r| r.name == name) {
        r.stopped = true;
        let _ = r.child.lock().unwrap_or_else(|e| e.into_inner()).kill();
        found = true;
    }
    found
}

/// Like `run_job`, but in a child process when `use_child_process` was
/// called. A stopped job is recorded as stopped.
pub fn run_job_isolated(store: &Store, job: &Job, progress: Progress) -> RunRecord {
    let Some(exe) = CHILD_EXE.get() else {
        return run_job(store, job, progress);
    };
    use std::io::BufRead;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let started = now();
    let fail = |summary: String| {
        let rec = RunRecord {
            started,
            finished: now(),
            ok: false,
            summary,
            sources: job.sources.clone(),
            ..Default::default()
        };
        let _ = store.record(&job.name, rec.clone());
        rec
    };
    if is_running(&job.name) {
        return RunRecord {
            started,
            finished: now(),
            ok: false,
            summary: "already running".into(),
            ..Default::default()
        };
    }
    let child = Command::new(exe)
        .arg("--no-elevate")
        .arg("--config")
        .arg(&store.config_path)
        .args(["run", &job.name, "--progress"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return fail(format!("could not start the job process: {e}")),
    };
    let out = child.stdout.take();
    let child = std::sync::Arc::new(std::sync::Mutex::new(child));
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    running_list().push(Running {
        id,
        name: job.name.clone(),
        status: String::new(),
        started: Instant::now(),
        child: child.clone(),
        stopped: false,
    });
    let mut rec: Option<RunRecord> = None;
    if let Some(out) = out {
        for line in std::io::BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if let Some(m) = line.strip_prefix("P ") {
                if let Some(r) = running_list().iter_mut().find(|r| r.id == id) {
                    r.status = m.to_string();
                }
                progress(m);
            } else if let Some(j) = line.strip_prefix("R ") {
                rec = serde_json::from_str(j).ok();
            }
        }
    }
    // Poll rather than wait with the lock held, so Stop never blocks.
    let code = loop {
        match child.lock().unwrap_or_else(|e| e.into_inner()).try_wait() {
            Ok(Some(s)) => break s.code(),
            Ok(None) => {}
            Err(_) => break None,
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stopped = {
        let mut l = running_list();
        let stopped = l.iter().any(|r| r.id == id && r.stopped);
        l.retain(|r| r.id != id);
        stopped
    };
    match rec {
        Some(r) => r,
        None if stopped => fail("Stopped".into()),
        None => fail(format!(
            "the job process ended without a result (exit code {})",
            code.map_or("none".into(), |c| c.to_string())
        )),
    }
}

/// What a run that didn't fail produced.
struct Outcome {
    summary: String,
    warnings: u64,
    unreadable: u64,
}

impl Outcome {
    /// `summary`, led by how many items `errors` holds and the first few of
    /// their paths (each error reads "path: reason"). They go first so a
    /// one-line view of the summary still shows them.
    fn new(mut summary: String, warnings: u64, errors: &[String], verb: &str) -> Outcome {
        const SHOWN: usize = 3;
        if !errors.is_empty() {
            let n = errors.len();
            let names: Vec<&str> = errors
                .iter()
                .take(SHOWN)
                .map(|e| e.split_once(": ").map_or(e.as_str(), |(p, _)| p))
                .collect();
            let mut head = format!(
                "{n} {} could not be {verb}: {}{}",
                if n == 1 { "file" } else { "files" },
                names.join(", "),
                if n > SHOWN {
                    format!(" and {} more", n - SHOWN)
                } else {
                    String::new()
                }
            );
            if !summary.is_empty() {
                head.push_str("; ");
            }
            summary.insert_str(0, &head);
        }
        Outcome {
            summary,
            warnings,
            unreadable: errors.len() as u64,
        }
    }
}

fn run_inner(store: &Store, job: &Job, progress: Progress) -> Result<Outcome, String> {
    job.validate()?;
    let cfg = store.load()?;
    let shared = cfg.skip.clone();
    // Each source has its own skipped paths; mirror and sync have one source.
    let ignore = job
        .ignore_with(&job.sources[0], &shared)
        .map_err(|e| e.to_string())?;
    match job.kind {
        Kind::Versioned => {
            let mut repo = open_or_init_repo(Path::new(&job.destination), job.compression)?;

            let mut parts = Vec::new();
            let mut warnings = 0u64;
            let mut unreadable: Vec<String> = Vec::new();
            let mut failed = Vec::new();
            // Destination lost data: shown first, even when the run fails.
            let mut lost: Vec<String> = Vec::new();

            // One shadow copy for all sources, so they match each other.
            let shadows = match job.vss {
                Vss::Off => None,
                mode => {
                    progress("making a shadow copy");
                    match btu_vss::ShadowSet::create(&job.sources) {
                        Ok(set) => {
                            for (p, why) in &set.unsupported {
                                if mode == Vss::Require {
                                    return Err(format!("{p}: no shadow copy: {why}"));
                                }
                                warnings += 1;
                                parts.push(format!("{p}: no shadow copy ({why}), read live"));
                            }
                            Some(set)
                        }
                        Err(e) if mode == Vss::Require => {
                            return Err(format!("no shadow copy: {e}"));
                        }
                        Err(e) => {
                            warnings += 1;
                            parts.push(format!("no shadow copy ({e}), files read live"));
                            None
                        }
                    }
                }
            };

            for src in &job.sources {
                let opts = match shadows.as_ref().and_then(|set| {
                    set.map(Path::new(src)).map(|root| (root, set.taken_ns))
                }) {
                    Some((root, taken)) => backup::Options {
                        read_from: Some(root),
                        taken_ns: Some(taken),
                        partition: None,
                    },
                    None => backup::Options::default(),
                };
                let ignore = job.ignore_with(src, &shared).map_err(|e| e.to_string())?;
                let r = backup::backup_with(&mut repo, Path::new(src), &ignore, &opts, &mut |p| {
                    progress(&format!(
                        "{} files, {} read  {}",
                        p.stats.files,
                        btu_core_human(p.stats.bytes_read),
                        p.current.display()
                    ))
                });
                match r {
                    Ok((id, snap, s)) => {
                        unreadable.extend(snap.errors.iter().cloned());
                        parts.push(format!(
                            "{}: snapshot {}{}, {} files, {} new data",
                            src,
                            &id[..12],
                            if snap.vss { " (shadow copy)" } else { "" },
                            s.files,
                            btu_core_human(s.bytes_stored)
                        ));
                        if s.restored_files > 0 {
                            // Lead with it: the destination is losing data.
                            warnings += s.restored_files;
                            lost.push(restored_warning(src, &snap.restored));
                        }
                        if job.test_restore > 0 {
                            progress("test restore");
                            match testrestore::test_restore(
                                &repo,
                                &snap,
                                Some(job.test_restore as usize),
                                None,
                                false,
                                &mut |_, _, _| {},
                            ) {
                                Ok(t) if t.ok() => {}
                                Ok(t) => failed.push(format!(
                                    "{src}: test restore failed for {} files",
                                    t.failures.len()
                                )),
                                Err(e) => failed.push(format!("{src}: test restore: {e}")),
                            }
                        }
                    }
                    Err(e) => failed.push(format!("{src}: {e}")),
                }
            }
            // Release the shadow copies before the slower clean-up work.
            drop(shadows);
            if !job.retention.is_empty() {
                progress("removing old snapshots");
                let own = own_snapshots(&job.sources);
                let f = forget::forget_where(&mut repo, &job.retention.policy(), false, &own)
                    .map_err(|e| e.to_string())?;
                if f.forgotten > 0 {
                    let p = forget::prune(&mut repo, false, &mut |_, _| {})
                        .map_err(|e| e.to_string())?;
                    parts.push(format!(
                        "forgot {} old snapshots, freed {}",
                        f.forgotten,
                        btu_core_human(p.bytes_freed)
                    ));
                }
            }
            match verify_after_run(store, job, &mut repo, &mut *progress) {
                Ok(Some(p)) => parts.push(p),
                Ok(None) => {}
                Err(e) => failed.push(e),
            }
            if failed.is_empty() {
                lost.extend(parts);
                Ok(Outcome::new(lost.join("; "), warnings, &unreadable, "read"))
            } else {
                lost.extend(failed);
                Err(lost.join("; "))
            }
        }
        Kind::Folders => {
            let mut sources = Vec::new();
            for s in &job.sources {
                let ig = job.ignore_with(s, &shared).map_err(|e| e.to_string())?;
                sources.push((PathBuf::from(s), ig));
            }
            let dest = Path::new(&job.destination);
            // Untagged versions are only taken over where no other job
            // keeps plain-folder versions; see `folders`.
            let shared_dest = cfg.jobs.iter().any(|o| {
                o.name != job.name
                    && o.kind == Kind::Folders
                    && fsutil::same(Path::new(&o.destination), dest)
            });
            let opts = folders::Opts {
                retention: job.retention.policy(),
                check_copies: job.check_copies,
                adopt: !shared_dest,
            };
            let s = folders::run(&job.name, &sources, dest, &opts, &mut |cur| progress(cur))?;
            Ok(Outcome::new(s.summary(), 0, &s.errors, "copied"))
        }
        Kind::Mirror | Kind::Update => {
            let opts = mirror::MirrorOpts {
                keep_deleted: job.keep_deleted,
                delete_extra: job.kind == Kind::Mirror,
                check_copies: job.check_copies,
                dry_run: false,
            };
            let dest = Path::new(&job.destination);
            let mut s = mirror::mirror_with(
                Path::new(&job.sources[0]),
                dest,
                &ignore,
                &opts,
                &mut |_, cur| progress(cur),
            )?;
            let mut summary = s.summary();
            prune_undo(job, &[dest], &mut summary, &mut s.errors);
            Ok(Outcome::new(summary, 0, &s.errors, "copied"))
        }
        Kind::Sync => {
            let (a, b) = (Path::new(&job.sources[0]), Path::new(&job.destination));
            let mut s = sync::sync_with(
                a,
                b,
                &ignore,
                job.keep_deleted,
                job.conflict,
                &store.sync_state_path(&job.name),
                &mut |cur| progress(cur),
            )?;
            let mut summary = s.summary();
            prune_undo(job, &[a, b], &mut summary, &mut s.errors);
            Ok(Outcome::new(summary, 0, &s.errors, "copied"))
        }
        Kind::Partition => run_partition(store, job, &shared, progress),
    }
}

/// A repository job's own snapshots: made on this computer from one of
/// `sources`. Its retention rules leave the rest of a shared repository
/// alone.
fn own_snapshots(sources: &[String]) -> impl Fn(&btu_core::Snapshot) -> bool + '_ {
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    move |s| {
        s.host.eq_ignore_ascii_case(&host)
            && sources
                .iter()
                .any(|src| fsutil::same(Path::new(src), Path::new(&s.source)))
    }
}

fn open_or_init_repo(dest: &Path, compression: Option<Compression>) -> Result<Repo, String> {
    let empty = !dest.exists()
        || std::fs::read_dir(dest)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
    let mut repo = if empty {
        Repo::init(dest, compression.unwrap_or(Compression::DEFAULT))
    } else {
        Repo::open(dest)
    }
    .map_err(|e| e.to_string())?;
    if let Some(c) = compression {
        repo.set_compression(c);
    }
    Ok(repo)
}

/// Convert `btu_scan::partitions::Partition` into snapshot metadata.
pub fn partition_info_for(root: &str) -> PartitionInfo {
    partition_info(root, btu_scan::partitions::inspect(root))
}

pub fn partition_info(root: &str, part: Option<btu_scan::partitions::Partition>) -> PartitionInfo {
    match part {
        Some(p) => PartitionInfo {
            mount: p.root,
            volume_guid: p.volume_guid,
            label: p.label,
            filesystem: p.filesystem,
            style: p.style.as_str().to_string(),
            disk_number: p.disk_number,
            partition_number: p.partition_number,
            offset: p.offset,
            size: p.size,
            sector_size: p.sector_size,
            cluster_size: p.cluster_size,
            partition_id: p.partition_id,
            partition_type: p.partition_type,
            is_system: p.is_system,
        },
        None => PartitionInfo {
            mount: root.to_string(),
            ..Default::default()
        },
    }
}

/// Where a partition backup reads from: a shadow copy when the volume
/// supports one, else the live volume (FAT partitions such as EFI System).
/// Keep it alive until reading is done; dropping it releases the copy.
pub struct PartitionSource {
    /// Raw device to image, without a trailing `\`.
    pub device: String,
    /// Folder root to read files from.
    pub root: PathBuf,
    pub taken_ns: u64,
    pub shadows: Option<btu_vss::ShadowSet>,
}

impl PartitionSource {
    pub fn vss(&self) -> bool {
        self.shadows.is_some()
    }

    /// Live reads only for real disk partitions that VSS can't copy.
    pub fn live(p: Option<&btu_scan::partitions::Partition>) -> bool {
        p.is_some_and(|p| !p.vss_supported && p.disk_number.is_some())
    }

    /// `part` is `btu_scan::partitions::inspect(root)`.
    pub fn open(
        root: &str,
        part: Option<&btu_scan::partitions::Partition>,
    ) -> Result<PartitionSource, String> {
        if let Some(p) = part.filter(|p| !p.can_image()) {
            let fs = if p.filesystem.is_empty() { "unknown" } else { p.filesystem.as_str() };
            return Err(format!(
                "{root} is not a disk partition and its filesystem ({fs}) has no shadow copy support; it can't be backed up as a partition"
            ));
        }
        if Self::live(part) {
            let taken_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            return Ok(PartitionSource {
                device: btu_scan::partitions::device_path(root),
                root: PathBuf::from(root),
                taken_ns,
                shadows: None,
            });
        }
        let shadows = btu_vss::ShadowSet::create(&[root])
            .map_err(|e| format!("partition backup requires a shadow copy: {e}"))?;
        if let Some((p, why)) = shadows.unsupported.first() {
            return Err(format!("partition backup requires a shadow copy ({p}: {why})"));
        }
        let shadow_root = shadows
            .map(Path::new(root))
            .ok_or_else(|| format!("partition backup requires a shadow copy of {root}"))?;
        let device = shadows
            .shadows()
            .iter()
            .find(|sh| sh.volume.eq_ignore_ascii_case(root))
            .map(|sh| sh.device.clone())
            .ok_or_else(|| format!("no shadow copy device found for {root}"))?;
        Ok(PartitionSource {
            device,
            root: shadow_root,
            taken_ns: shadows.taken_ns,
            shadows: Some(shadows),
        })
    }
}

fn run_partition(
    store: &Store,
    job: &Job,
    shared: &crate::config::SkipList,
    progress: Progress,
) -> Result<Outcome, String> {
    let root = btu_scan::partitions::normalize_root(&job.sources[0])
        .ok_or_else(|| format!("{} is not a partition root", job.sources[0]))?;
    let part = btu_scan::partitions::inspect(&root);
    let name = part.as_ref().map_or_else(|| root.clone(), |p| p.name());
    let ignore = job.ignore_with(&root, shared).map_err(|e| e.to_string())?;
    let mut repo = open_or_init_repo(Path::new(&job.destination), job.compression)?;

    // VSS whenever the volume supports it; FAT partitions (EFI) are read live.
    progress(if PartitionSource::live(part.as_ref()) {
        "opening the volume"
    } else {
        "making a shadow copy"
    });
    let src = PartitionSource::open(&root, part.as_ref())?;
    let info = partition_info(&root, part);
    let shadow_root = src.root.clone();
    let shadow_dev = src.device.clone();
    let taken_ns = src.taken_ns;
    let vss = src.vss();
    let read_from = if vss { "shadow copy" } else { "live volume" };

    let mut parts = Vec::new();
    let mut warnings = 0u64;
    let mut unreadable: Vec<String> = Vec::new();
    let mut failed = Vec::new();
    let mut lost: Vec<String> = Vec::new();

    let snap_result = match job.partition_mode {
        PartitionMode::Image => {
            progress(&format!("imaging partition {name}"));
            match partition::image_volume(
                &mut repo,
                &shadow_dev,
                &shadow_root,
                info,
                &ignore,
                job.image_all_sectors,
                vss,
                Some(taken_ns),
                &mut |p| {
                    let pct = if p.total > 0 {
                        (p.offset as f64 * 100.0 / p.total as f64).min(100.0)
                    } else {
                        0.0
                    };
                    progress(&format!(
                        "{pct:.0}% ({} / {})  {} stored",
                        btu_core_human(p.offset),
                        btu_core_human(p.total),
                        btu_core_human(p.stats.bytes_stored)
                    ));
                },
            ) {
                Ok((id, snap, s)) => {
                    unreadable.extend(snap.errors.iter().cloned());
                    let mut desc = format!(
                        "{name}: partition image {} ({read_from}), {}, {} blocks, {} written",
                        &id[..12],
                        btu_core_human(s.total_bytes),
                        s.blocks_stored,
                        btu_core_human(s.bytes_stored)
                    );
                    if let Some(file) = snap.container() {
                        desc.push_str(&format!(", file {file}"));
                    }
                    if s.unallocated_bytes > 0 {
                        desc.push_str(&format!(", {} free skipped", btu_core_human(s.unallocated_bytes)));
                    }
                    if s.excluded_bytes > 0 {
                        desc.push_str(&format!(", {} excluded", btu_core_human(s.excluded_bytes)));
                    }
                    parts.push(desc);
                    Ok(snap)
                }
                Err(e) => Err(format!("{name}: {e}")),
            }
        }
        PartitionMode::Files => {
            let opts = backup::Options {
                read_from: Some(shadow_root),
                taken_ns: Some(taken_ns),
                partition: Some(info),
            };
            match backup::backup_with(&mut repo, Path::new(&root), &ignore, &opts, &mut |p| {
                progress(&format!(
                    "{} files, {} read  {}",
                    p.stats.files,
                    btu_core_human(p.stats.bytes_read),
                    p.current.display()
                ))
            }) {
                Ok((id, snap, s)) => {
                    unreadable.extend(snap.errors.iter().cloned());
                    parts.push(format!(
                        "{name}: partition snapshot {} ({read_from}), {} files, {} new data",
                        &id[..12],
                        s.files,
                        btu_core_human(s.bytes_stored)
                    ));
                    if s.restored_files > 0 {
                        warnings += s.restored_files;
                        lost.push(restored_warning(&root, &snap.restored));
                    }
                    Ok(snap)
                }
                Err(e) => Err(format!("{name}: {e}")),
            }
        }
    };

    // Release the shadow copy before verification and pruning.
    drop(src);

    match snap_result {
        Ok(snap) => {
            if job.test_restore > 0 {
                progress(if snap.is_image() {
                    "verifying sample image blocks"
                } else {
                    "test restore"
                });
                match testrestore::test_restore(
                    &repo,
                    &snap,
                    Some(job.test_restore as usize),
                    None,
                    false,
                    &mut |_, _, _| {},
                ) {
                    Ok(t) if t.ok() => {}
                    Ok(t) => failed.push(format!(
                        "{name}: test restore failed for {} {}",
                        t.failures.len(),
                        if snap.is_image() { "blocks" } else { "files" }
                    )),
                    Err(e) => failed.push(format!("{name}: test restore: {e}")),
                }
            }
        }
        Err(e) => failed.push(e),
    }

    if !job.retention.is_empty() {
        progress("removing old snapshots");
        let own = own_snapshots(std::slice::from_ref(&root));
        let f = forget::forget_where(&mut repo, &job.retention.policy(), false, &own)
            .map_err(|e| e.to_string())?;
        if f.forgotten > 0 {
            let p = forget::prune(&mut repo, false, &mut |_, _| {})
                .map_err(|e| e.to_string())?;
            parts.push(format!(
                "forgot {} old snapshots, freed {}",
                f.forgotten,
                btu_core_human(p.bytes_freed)
            ));
        }
    }
    match verify_after_run(store, job, &mut repo, &mut *progress) {
        Ok(Some(p)) => parts.push(p),
        Ok(None) => {}
        Err(e) => failed.push(e),
    }
    if failed.is_empty() {
        lost.extend(parts);
        Ok(Outcome::new(lost.join("; "), warnings, &unreadable, "read"))
    } else {
        lost.extend(failed);
        Err(lost.join("; "))
    }
}

/// Remove undo folders older than the job's `undo_days` under `roots`.
fn prune_undo(job: &Job, roots: &[&Path], summary: &mut String, errors: &mut Vec<String>) {
    if job.undo_days == 0 {
        return;
    }
    let mut removed = 0;
    for r in roots {
        let (n, e) = mirror::prune_undo(r, job.undo_days, now());
        removed += n;
        errors.extend(e);
    }
    if removed > 0 {
        summary.push_str(&format!(
            ", {removed} undo {} older than {} days removed",
            if removed == 1 { "folder" } else { "folders" },
            job.undo_days
        ));
    }
}

/// The warning for files whose data the destination had lost.
fn restored_warning(src: &str, files: &[String]) -> String {
    const SHOWN: usize = 3;
    let n = files.len();
    format!(
        "WARNING: {src}: the destination had lost the data of {n} {}, stored again: {}{}",
        if n == 1 { "file" } else { "files" },
        files[..n.min(SHOWN)].join(", "),
        if n > SHOWN {
            format!(" and {} more", n - SHOWN)
        } else {
            String::new()
        }
    )
}

/// Is a full verify due for `job`, given when it last passed one?
pub fn full_verify_due(job: &Job, state: &State, now: u64) -> bool {
    job.full_verify_days > 0
        && state
            .last_full_verify
            .get(&job.name)
            .is_none_or(|&t| now.saturating_sub(t) >= u64::from(job.full_verify_days) * 86_400)
}

/// The verify a versioned job asks for after its run: full when one is due,
/// else quick when `verify` is on. `Ok(None)` when there is nothing to do,
/// `Err` when the repository is missing or damaged data.
fn verify_after_run(
    store: &Store,
    job: &Job,
    repo: &mut Repo,
    progress: Progress,
) -> Result<Option<String>, String> {
    let full = full_verify_due(job, &store.load_state(), now());
    if !full && !job.verify {
        return Ok(None);
    }
    progress(if full { "full verify" } else { "verifying" });
    let r = verify::verify(repo, full, &mut |done, total| {
        if done % 256 == 0 || done == total {
            progress(&format!("full verify: {done} of {total} blocks"));
        }
    })
    .map_err(|e| format!("verify: {e}"))?;
    if !r.ok() {
        let mut bad = Vec::new();
        if !r.missing.is_empty() {
            bad.push(format!("{} chunks missing", r.missing.len()));
        }
        if !r.damaged.is_empty() {
            bad.push(format!("{} chunks damaged", r.damaged.len()));
        }
        if !r.missing_images.is_empty() {
            bad.push(format!("image files missing: {}", r.missing_images.join(", ")));
        }
        for (name, why) in &r.damaged_images {
            bad.push(format!("image file {name} damaged: {why}"));
        }
        if !r.bad_snapshots.is_empty() {
            bad.push(format!("{} snapshots unreadable", r.bad_snapshots.len()));
        }
        return Err(format!(
            "verify FAILED: {}; run 'btu verify \"{}\" --full' for details",
            bad.join(", "),
            job.destination
        ));
    }
    if full {
        if let Err(e) = store.record_full_verify(&job.name, now()) {
            progress(&format!("could not save the verify time: {e}"));
        }
        Ok(Some(format!("full verify OK ({} chunks re-read)", r.stored)))
    } else {
        Ok(Some("verify OK".into()))
    }
}

fn btu_core_human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Is the PC running on battery? `false` when plugged in, without a
/// battery, or when Windows can't say. Tests set `BTU_TEST_ON_BATTERY` to
/// `1` or `0` to pretend.
pub fn on_battery() -> bool {
    if let Some(v) = std::env::var_os("BTU_TEST_ON_BATTERY") {
        return v == "1";
    }
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: SYSTEM_POWER_STATUS is plain data; all-zero is a valid value,
    // and the pointer is to a live local of the right type.
    let mut st: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    (unsafe { GetSystemPowerStatus(&mut st) } != 0) && st.ACLineStatus == 0
}

/// Jobs whose schedule says they should run now. Jobs that wait for mains
/// power are left out while the PC runs on battery.
pub fn due_jobs(store: &Store) -> Result<Vec<Job>, String> {
    let cfg = store.load()?;
    let state = store.load_state();
    let t = now();
    let battery = on_battery();
    Ok(cfg
        .jobs
        .into_iter()
        .filter(|j| {
            j.enabled
                && !(j.skip_on_battery && battery)
                && j.schedule
                    .is_due(state.last.get(&j.name).map(|r| r.started), t, j.catch_up)
        })
        .collect())
}

/// When `job` will next start by its schedule (`now` if it is due now).
/// `None` for disabled and manual jobs.
pub fn next_run(job: &Job, state: &State, now: u64) -> Option<u64> {
    if !job.enabled {
        return None;
    }
    let last = state.last.get(&job.name).map(|r| r.started);
    job.schedule.next_run(last, now, job.catch_up)
}

/// How long to wait after the last change before running a watched job, and
/// the longest a stream of changes can delay it.
const QUIET: Duration = Duration::from_secs(30);
const MAX_DELAY: Duration = Duration::from_secs(300);
const TICK: Duration = Duration::from_secs(5);
/// How often the agent re-reads the job file and checks schedules.
const CFG_EVERY: Duration = Duration::from_secs(30);

/// The agent's waits: (quiet, max delay, tick, config check). Tests set
/// `BTU_TEST_FAST_AGENT` so a watched job runs a second after a change
/// instead of half a minute.
fn timing() -> (Duration, Duration, Duration, Duration) {
    if std::env::var_os("BTU_TEST_FAST_AGENT").is_some() {
        let ms = Duration::from_millis;
        (ms(1000), ms(5000), ms(200), ms(1000))
    } else {
        (QUIET, MAX_DELAY, TICK, CFG_EVERY)
    }
}

/// Run until `stop` is set: start scheduled jobs when due, and watched jobs
/// shortly after their files change. `log` gets one line per event.
pub fn agent(store: &Store, stop: &AtomicBool, log: &mut dyn FnMut(&str)) {
    log(&format!(
        "agent started, config {}",
        store.config_path.display()
    ));
    let (tx, rx) = channel::<String>();
    let mut watches: HashMap<(String, String), Watch> = HashMap::new();
    // Job name -> (first change, last change) not yet acted on.
    let mut pending: HashMap<String, (Instant, Instant)> = HashMap::new();
    let mut last_cfg_check = Instant::now() - Duration::from_secs(3600);
    // Watched jobs held back until the PC is plugged in (logged once).
    let mut waiting_for_power: HashSet<String> = HashSet::new();
    let mut jobs: Vec<Job> = Vec::new();
    let (quiet, max_delay, tick, cfg_every) = timing();

    while !stop.load(Ordering::Relaxed) {
        if last_cfg_check.elapsed() >= cfg_every {
            last_cfg_check = Instant::now();
            match store.load() {
                Ok(cfg) => jobs = cfg.jobs,
                Err(e) => log(&format!("can't read config: {e}")),
            }
            sync_watches(&jobs, &mut watches, &tx, log);
            match due_jobs(store) {
                Ok(due) => {
                    for job in due {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        log(&format!("running '{}' (scheduled)", job.name));
                        run_logged(store, &job, log);
                        pending.remove(&job.name);
                        drain(&rx);
                    }
                }
                Err(e) => log(&format!("can't check schedules: {e}")),
            }
        }

        // Collect change notifications.
        while let Ok(name) = rx.try_recv() {
            let now = Instant::now();
            pending
                .entry(name)
                .and_modify(|p| p.1 = now)
                .or_insert((now, now));
        }
        let ready: Vec<String> = pending
            .iter()
            .filter(|(_, (first, last))| last.elapsed() >= quiet || first.elapsed() >= max_delay)
            .map(|(n, _)| n.clone())
            .collect();
        let battery = !ready.is_empty() && on_battery();
        for name in ready {
            let job = jobs.iter().find(|j| j.name == name && j.enabled);
            if let Some(job) = job
                && job.skip_on_battery
                && battery
            {
                // Keep it pending: it runs once the PC is plugged in.
                if waiting_for_power.insert(name.clone()) {
                    log(&format!(
                        "'{}' waits for mains power (files changed)",
                        job.name
                    ));
                }
                continue;
            }
            waiting_for_power.remove(&name);
            pending.remove(&name);
            if let Some(job) = job {
                log(&format!("running '{}' (files changed)", job.name));
                run_logged(store, job, log);
                // The job's own writes (sync) shouldn't trigger it again.
                drain(&rx);
            }
        }
        std::thread::sleep(tick);
    }
    log("agent stopped");
}

fn drain(rx: &Receiver<String>) {
    while rx.try_recv().is_ok() {}
}

fn run_logged(store: &Store, job: &Job, log: &mut dyn FnMut(&str)) {
    let rec = run_job_isolated(store, job, &mut |_| {});
    log(&format!(
        "'{}' {} in {}s: {}",
        job.name,
        if rec.ok { "finished" } else { "FAILED" },
        rec.finished.saturating_sub(rec.started),
        rec.summary
    ));
}

/// Start watches for watched jobs' folders, stop ones no longer wanted.
fn sync_watches(
    jobs: &[Job],
    watches: &mut HashMap<(String, String), Watch>,
    tx: &std::sync::mpsc::Sender<String>,
    log: &mut dyn FnMut(&str),
) {
    let mut wanted = Vec::new();
    for j in jobs.iter().filter(|j| j.enabled && j.watch && j.kind != Kind::Partition) {
        let mut folders = j.sources.clone();
        if j.kind == Kind::Sync {
            folders.push(j.destination.clone());
        }
        for f in folders {
            wanted.push((j.name.clone(), f));
        }
    }
    watches.retain(|k, _| wanted.contains(k));
    for key in wanted {
        if watches.contains_key(&key) {
            continue;
        }
        match Watch::start(Path::new(&key.1), key.0.clone(), tx.clone()) {
            Ok(w) => {
                log(&format!("watching {} for '{}'", key.1, key.0));
                watches.insert(key, w);
            }
            Err(e) => log(&e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Outcome;

    #[test]
    fn summary_names_unreadable_files() {
        let none = Outcome::new("done".into(), 1, &[], "read");
        assert_eq!(
            (none.summary.as_str(), none.warnings, none.unreadable),
            ("done", 1, 0)
        );

        let errs = [r"C:\a\x.db: access denied".to_string()];
        let one = Outcome::new("done".into(), 0, &errs, "read");
        assert_eq!(one.summary, r"1 file could not be read: C:\a\x.db; done");
        assert_eq!(one.unreadable, 1);

        let errs: Vec<String> = (1..=5).map(|i| format!("f{i}: locked")).collect();
        let many = Outcome::new(String::new(), 0, &errs, "copied");
        assert_eq!(
            many.summary,
            "5 files could not be copied: f1, f2, f3 and 2 more"
        );
        assert_eq!(many.unreadable, 5);
    }
}

//! Run a job, and the agent loop that runs jobs on schedule and on change.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use btu_core::archive::Archive;
use btu_core::{Compression, PartitionInfo, Repo, backup, forget, partition, testrestore, verify};

use crate::config::{CheckKind, Job, Kind, RunRecord, State, Store, Vss};
use crate::options::{Counts, RunInfo};
use crate::watch::Watch;
use crate::{folders, fsutil, mirror, sync};

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What a running job reports as it goes: a status line.
pub type Progress<'a> = &'a mut dyn FnMut(&str);

/// The checks a backup job can run after it, named as in its options, so
/// the status line says which one is running.
pub const CHECK_COMPARE: &str = "compare with source";
pub const CHECK_TEST: &str = "test restore";
pub const CHECK_QUICK: &str = "quick check";
pub const CHECK_FULL: &str = "full check";

/// The checks this run of `job` will do, in order: comparing with the
/// source (or a test restore), then the backup file's own check, full when
/// one is due. Each is shown as "check 1 of 2: ..." while it runs.
struct Checks {
    first: Option<&'static str>,
    file: Option<&'static str>,
}

impl Checks {
    fn of(store: &Store, job: &Job) -> Checks {
        let full = full_verify_due(job, &store.load_state(), now());
        Checks {
            first: if job.compare_source {
                Some(CHECK_COMPARE)
            } else if job.test_restore > 0 && job.kind != Kind::Partition {
                Some(CHECK_TEST)
            } else {
                None
            },
            file: if full {
                Some(CHECK_FULL)
            } else if job.verify {
                Some(CHECK_QUICK)
            } else {
                None
            },
        }
    }

    fn full(&self) -> bool {
        self.file == Some(CHECK_FULL)
    }

    /// The label for the first check (compare or test restore).
    fn first_label(&self) -> String {
        self.label(1, self.first.unwrap_or(CHECK_COMPARE))
    }

    /// The label for the backup file's check.
    fn file_label(&self) -> String {
        self.label(1 + usize::from(self.first.is_some()), self.file.unwrap_or(CHECK_QUICK))
    }

    fn label(&self, k: usize, name: &str) -> String {
        let n = usize::from(self.first.is_some()) + usize::from(self.file.is_some());
        if n > 1 { format!("check {k} of {n}: {name}") } else { name.to_string() }
    }
}

/// "1,234 of 56,789 blocks (2%)".
fn blocks_done(d: u64, t: u64) -> String {
    let pct = if t > 0 { d as f64 * 100.0 / t as f64 } else { 100.0 };
    format!("{d} of {t} blocks ({pct:.0}%)")
}

/// Run one job now and record the result. Returns the record.
pub fn run_job(store: &Store, job: &Job, progress: Progress) -> RunRecord {
    let started = now();
    // A destination on a drive named by serial number or label: the drive
    // that has it now.
    let (job, result) = match job.resolved() {
        Ok(j) => {
            let r = crate::netshares::connect(&j).and_then(|()| run_inner(store, &j, progress));
            (j, r)
        }
        Err(e) => (job.clone(), Err(e)),
    };
    let job = &job;
    let (ok, summary, warnings, unreadable, counts) = match result {
        Ok(o) => (true, o.summary, o.warnings, o.unreadable, o.counts),
        Err(e) => (false, e, 0, 0, None),
    };
    let rec = RunRecord {
        started,
        finished: now(),
        ok,
        summary,
        warnings,
        unreadable,
        sources: job.sources.clone(),
        kind: Some(job.kind),
        counts,
        info: Some(run_info(job)),
    };
    if let Err(e) = store.record(&job.name, rec.clone()) {
        progress(&format!("could not save run history: {e}"));
    }
    rec
}

/// Where `job` ran and the drives it used, for the run history.
pub fn run_info(job: &Job) -> RunInfo {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let user = match (env("USERDOMAIN"), env("USERNAME")) {
        (d, u) if d.is_empty() => u,
        (d, u) => format!("{d}\\{u}"),
    };
    let source = job.sources.first().cloned().unwrap_or_default();
    let local = |p: &str| {
        !p.is_empty() && !btu_git::is_github(p) && !crate::vdisk::is_virtual(p)
            && btu_scan::partitions::parse_disk_source(p).is_none()
    };
    let src = if local(&source) { crate::volume::where_is(&source) } else { Default::default() };
    let dst = if job.destination.is_empty() { Default::default() } else { crate::volume::where_is(&job.destination) };
    RunInfo {
        computer: env("COMPUTERNAME"),
        user,
        source,
        source_serial: src.serial,
        source_free: src.free,
        dest: job.destination.clone(),
        dest_serial: dst.serial,
        dest_free: dst.free,
    }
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
        // Kept: a process that aborts (out of memory, say) says why only here.
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return fail(format!("could not start the job process: {e}")),
    };
    let out = child.stdout.take();
    // Read on its own thread so a chatty stderr can never fill its pipe and
    // stall the child. Only the last few lines are kept.
    let err_tail = child.stderr.take().map(|err| {
        std::thread::spawn(move || {
            let mut tail: std::collections::VecDeque<String> = std::collections::VecDeque::new();
            for line in std::io::BufReader::new(err).lines() {
                let Ok(line) = line else { break };
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                if tail.len() == 3 {
                    tail.pop_front();
                }
                tail.push_back(line.chars().take(300).collect());
            }
            Vec::from(tail).join("; ")
        })
    });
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
    let with_cleanup = |summary: String| match discard_unfinished(job) {
        Some(m) => format!("{summary}; {m}"),
        None => summary,
    };
    let said = err_tail.and_then(|t| t.join().ok()).unwrap_or_default();
    match rec {
        Some(r) => r,
        None if stopped => fail(with_cleanup("Stopped".into())),
        None => fail(with_cleanup(format!(
            "the job process ended without a result (exit code {}{}){}",
            code.map_or("none".into(), |c| c.to_string()),
            code.and_then(exit_meaning).map_or(String::new(), |m| format!(", {m}")),
            if said.is_empty() { String::new() } else { format!(": {said}") }
        ))),
    }
}

/// What a Windows exit code means, for the crashes a job process can have.
fn exit_meaning(code: i32) -> Option<&'static str> {
    match code as u32 {
        0xC000_0409 => Some("the program aborted itself"),
        0xC000_00FD => Some("stack overflow"),
        0xC000_0005 => Some("access violation"),
        0xC000_0017 | 0xC000_012D => Some("out of memory"),
        0xC000_0374 => Some("heap corruption"),
        _ => None,
    }
}

/// What a run that didn't fail produced.
struct Outcome {
    summary: String,
    warnings: u64,
    unreadable: u64,
    counts: Option<Counts>,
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
            counts: None,
        }
    }

    fn with(mut self, c: Counts) -> Outcome {
        self.counts = Some(c);
        self
    }
}

fn run_inner(store: &Store, job: &Job, progress: Progress) -> Result<Outcome, String> {
    job.validate()?;
    let cfg = store.load()?;
    let shared = cfg.skip.clone();
    let options = job.options_in(&cfg);
    // Each source has its own skipped paths; mirror and sync have one source.
    let ignore = job
        .ignore_with(&job.sources[0], &shared)
        .map_err(|e| e.to_string())?;
    match job.kind {
        Kind::Versioned => {
            let mut repo = open_or_init_repo(Path::new(&job.destination), job.compression)?;

            let mut parts = Vec::new();
            let mut warnings = 0u64;
            let mut counts = Counts::default();
            let mut unreadable: Vec<String> = Vec::new();
            let mut compared: HashSet<btu_core::snapshot::ChunkId> = HashSet::new();
            let mut failed = Vec::new();
            // Destination lost data: shown first, even when the run fails.
            let mut lost: Vec<String> = Vec::new();
            let checks = Checks::of(store, job);

            // Sources inside virtual disks: their partitions as drives,
            // read from a shadow copy of the disk files.
            let vmounts = crate::vdisk::Mounts::prepare(&job.sources, job.hyperv, &mut *progress)?;
            let real: Vec<&String> = job.sources.iter().filter(|s| !crate::vdisk::is_virtual(s)).collect();
            // One shadow copy for all sources, so they match each other.
            let shadows = match job.vss {
                Vss::Off => None,
                _ if real.is_empty() => None,
                mode => {
                    progress("making a shadow copy");
                    match btu_vss::ShadowSet::create(&real) {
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

            let roots = job.run_roots(&|s| read_path(vmounts.as_ref(), s).is_file());
            for root in &roots {
                let src = &root.folder;
                let mapped = match vmounts.as_ref().and_then(|m| m.map(src).map(|r| (r, m.taken_ns()))) {
                    Some(v) => Some(v),
                    None => shadows.as_ref().and_then(|set| set.map(Path::new(src)).map(|root| (root, set.taken_ns))),
                };
                let opts = match mapped {
                    Some((root, taken)) => backup::Options {
                        read_from: Some(root),
                        taken_ns: Some(taken),
                        partition: None,
                    },
                    None => backup::Options::default(),
                };
                let ignore = job.ignore_run(root, &shared).map_err(|e| e.to_string())?;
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
                        counts.changed += s.files.saturating_sub(s.unchanged_files);
                        counts.unchanged += s.unchanged_files;
                        counts.bytes += s.bytes_stored;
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
                        if job.test_restore > 0 || job.compare_source {
                            let label = checks.first_label();
                            let r = if job.compare_source {
                                // One read of what this run wrote, checked
                                // against the hashes taken from the source
                                // while it was read. Data already in the
                                // backup was checked when it was written.
                                progress(&format!("{label}: reading the new data back  {src}"));
                                let mut last = std::time::Instant::now();
                                testrestore::check_new_against_source(&repo, &snap, Some(&s.new_ids), &mut |done, total| {
                                    if last.elapsed().as_millis() >= 500 || done == total {
                                        last = std::time::Instant::now();
                                        let pct = if total > 0 { done as f64 * 100.0 / total as f64 } else { 100.0 };
                                        progress(&format!(
                                            "{label}: {} of {} read back ({pct:.0}%)  {src}",
                                            btu_core_human(done),
                                            btu_core_human(total)
                                        ));
                                    }
                                })
                                .map(|(t, good)| {
                                    compared.extend(good);
                                    t
                                })
                            } else {
                                progress(&format!(
                                    "{label}: restoring a sample of files and comparing them with the source  {src}"
                                ));
                                testrestore::test_restore(
                                    &repo,
                                    &snap,
                                    Some(job.test_restore as usize),
                                    None,
                                    false,
                                    &mut |_, _, _| {},
                                )
                            };
                            match r {
                                Ok(t) if t.ok() => {
                                    if job.compare_source {
                                        let m = format!("{src}: verified against the source ({} files)", t.checked);
                                        let _ = store.record_check(&job.name, CheckKind::Source, true, &m);
                                        parts.push(m);
                                    }
                                }
                                Ok(t) => {
                                    let m = format!(
                                        "{src}: {} failed for {} files: {}",
                                        if job.compare_source { CHECK_COMPARE } else { CHECK_TEST },
                                        t.failures.len(),
                                        t.failures.iter().take(5).cloned().collect::<Vec<_>>().join("; ")
                                    );
                                    if job.compare_source {
                                        let _ = store.record_check(&job.name, CheckKind::Source, false, &m);
                                    }
                                    failed.push(m)
                                }
                                Err(e) => failed.push(format!("{src}: test restore: {e}")),
                            }
                        }
                    }
                    Err(e) => failed.push(format!("{src}: {e}")),
                }
            }
            if let Some(m) = &vmounts {
                parts.push(m.copy().to_string());
            }
            // Release the shadow copies before the slower clean-up work.
            drop(shadows);
            drop(vmounts);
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
            match verify_after_run(store, job, &checks, &mut repo, &compared, &mut *progress) {
                Ok(Some(p)) => parts.push(p),
                Ok(None) => {}
                Err(e) => failed.push(e),
            }
            if failed.is_empty() {
                lost.extend(parts);
                Ok(Outcome::new(lost.join("; "), warnings, &unreadable, "read").with(counts))
            } else {
                lost.extend(failed);
                Err(lost.join("; "))
            }
        }
        Kind::Folders => {
            let vmounts = crate::vdisk::Mounts::prepare(&job.sources, job.hyperv, &mut *progress)?;
            let roots = job.run_roots(&|s| read_path(vmounts.as_ref(), s).is_file());
            let read_from: Vec<(PathBuf, PathBuf)> = roots
                .iter()
                .filter_map(|r| Some((PathBuf::from(&r.folder), vmounts.as_ref()?.map(&r.folder)?)))
                .collect();
            let mut sources = Vec::new();
            for r in &roots {
                let ig = job.ignore_run(r, &shared).map_err(|e| e.to_string())?;
                sources.push((PathBuf::from(&r.folder), ig));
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
                read_from,
            };
            let s = folders::run(&job.name, &sources, dest, &opts, &mut |cur| progress(cur))?;
            if job.check_copies {
                record_copies(store, job, s.checked, &s.errors);
            }
            let counts = Counts {
                changed: s.copied,
                unchanged: s.linked + s.link_failed,
                bytes: s.bytes_copied,
                ..Default::default()
            };
            Ok(Outcome::new(s.summary(), 0, &s.errors, "copied").with(counts))
        }
        Kind::Mirror | Kind::Update => {
            let opts = mirror::MirrorOpts {
                keep_deleted: job.keep_deleted,
                delete_extra: job.kind == Kind::Mirror,
                check_copies: job.check_copies,
                dry_run: false,
                decisions: options.decisions,
                compare: options.compare,
                copy: options.copy,
            };
            let dest = Path::new(&job.destination);
            let vmounts = crate::vdisk::Mounts::prepare(&job.sources, job.hyperv, &mut *progress)?;
            let src = match vmounts.as_ref().and_then(|m| m.map(&job.sources[0])) {
                Some(p) => p,
                None => PathBuf::from(&job.sources[0]),
            };
            let mut s = mirror::mirror_with(
                &src,
                dest,
                &ignore,
                &opts,
                &mut |_, cur| progress(cur),
            )?;
            if job.check_copies {
                record_copies(store, job, s.checked, &s.errors);
            }
            let mut summary = s.summary();
            prune_undo(job, &[dest], &mut summary, &mut s.errors);
            let counts = s.counts();
            Ok(Outcome::new(summary, 0, &s.errors, "copied").with(counts))
        }
        Kind::Sync => {
            let (a, b) = (Path::new(&job.sources[0]), Path::new(&job.destination));
            let opts = sync::SyncOpts {
                keep_deleted: job.keep_deleted,
                conflict: job.conflict,
                decisions: options.decisions,
                compare: options.compare,
                copy: options.copy,
            };
            let mut s = sync::sync_opts(a, b, &ignore, &opts, &store.sync_state_path(&job.name), &mut |cur| progress(cur))?;
            let mut summary = s.summary();
            prune_undo(job, &[a, b], &mut summary, &mut s.errors);
            let counts = s.counts();
            Ok(Outcome::new(summary, s.left.len() as u64, &s.errors, "copied").with(counts))
        }
        Kind::Git => {
            let o = btu_git::backup(Path::new(&job.destination), &job.git_plan(false), &mut |s| progress(s))?;
            if o.failures().is_empty() {
                Ok(Outcome::new(o.summary(), o.warnings().len() as u64, &[], "copied"))
            } else {
                Err(o.summary())
            }
        }
        Kind::Partition => run_partition(store, job, &shared, progress).map_err(|e| match discard_unfinished(job) {
            Some(m) => format!("{e}; {m}"),
            None => e,
        }),
    }
}

/// After a partition backup that didn't finish (failed, stopped or killed):
/// put its file back as it was before, deleting it if it holds no finished
/// backup. What was done, if anything.
pub fn discard_unfinished(job: &Job) -> Option<String> {
    if !matches!(job.kind, Kind::Partition) {
        return None;
    }
    let path = job.resolved_or_same().backup_file();
    match Archive::discard_unfinished(&path) {
        Ok((_, true)) => Some(format!("deleted {}: it held no finished backup", path.display())),
        Ok((n, false)) if n > 0 => {
            Some(format!("removed {} of unfinished data from {}", btu_core_human(n), path.display()))
        }
        Ok(_) => None,
        // In use by another backup: that one cleans up after itself.
        Err(btu_core::Error::Invalid(_)) => None,
        Err(e) => Some(format!("could not clean up {}: {e}", path.display())),
    }
}

/// A repository job's own snapshots: made on this computer from one of
/// `sources`. Its retention rules leave the rest of a shared repository
/// alone.
/// Where a source is read from: its drive letter while a virtual disk is
/// mounted, else the path itself.
fn read_path(vmounts: Option<&crate::vdisk::Mounts>, s: &str) -> PathBuf {
    vmounts.and_then(|m| m.map(s)).unwrap_or_else(|| PathBuf::from(s))
}

/// The job's snapshots in a shared repository. Files picked one by one
/// are backed up as their folder taking only those names (see
/// [`Job::run_roots`]), which the snapshot's rules record: such a snapshot
/// is the job's when it took one of the job's files. Needs no look at the
/// disk, so it works for files inside a virtual disk too.
pub(crate) fn own_snapshots(sources: &[String]) -> impl Fn(&btu_core::Snapshot) -> bool + '_ {
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let picked: Vec<(PathBuf, String)> = sources
        .iter()
        .filter_map(|s| {
            let p = Path::new(s);
            Some((p.parent()?.to_path_buf(), p.file_name()?.to_string_lossy().to_lowercase()))
        })
        .collect();
    move |s| {
        let snap = Path::new(&s.source);
        if !s.host.eq_ignore_ascii_case(&host) {
            return false;
        }
        if sources.iter().any(|src| fsutil::same(Path::new(src), snap)) {
            return true;
        }
        let only = s.ignore.only_names();
        !only.is_empty()
            && picked
                .iter()
                .any(|(folder, name)| fsutil::same(folder, snap) && only.contains(&name.as_str()))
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

trait ReadSeek: std::io::Read + std::io::Seek {}
impl<T: std::io::Read + std::io::Seek> ReadSeek for T {}

/// One part opened for reading.
struct Opened {
    kind: btu_core::archive::PartKind,
    disk: String,
    name: String,
    src: Box<dyn ReadSeek>,
    /// The volume device it reads (a shadow copy, or the volume read live).
    device: Option<String>,
    bitmap: Option<partition::ClusterBitmap>,
    excluded: Vec<(u64, u64)>,
    opts: partition::ImageOptions,
}

/// Back up everything `plan` names into `archive` as one version: every
/// volume read from one set of shadow copies taken at the same instant
/// (FAT volumes, and unlettered ones VSS refuses, read live), raw
/// partitions and disk areas read off the disk. `ignore(root)` gives the
/// rules for each volume. `compare` asks for the compare with the source
/// afterwards, shown under that label.
#[allow(clippy::too_many_arguments)]
pub fn back_up_plan(
    archive: &mut Archive,
    plan: &crate::diskplan::Plan,
    ignore: &dyn Fn(&str) -> Result<btu_core::Ignore, String>,
    all_sectors: bool,
    compression: Compression,
    full: bool,
    compare: Option<&str>,
    progress: &mut dyn FnMut(&str),
) -> Result<(btu_core::archive::Version, Option<btu_core::archive::CompareReport>), String> {
    use crate::diskplan::Read;
    use btu_core::archive::PartKind;
    let vols = plan.volumes();
    if let Some(v) = vols.iter().find(|v| !v.can_image()) {
        let fs = if v.filesystem.is_empty() { "unknown" } else { v.filesystem.as_str() };
        return Err(format!(
            "{} is not a disk partition and its filesystem ({fs}) has no shadow copy support; it can't be backed up as a partition",
            v.name()
        ));
    }
    let want: Vec<&str> = vols
        .iter()
        .filter(|v| !PartitionSource::live(Some(v)))
        .map(|v| v.root.as_str())
        .collect();
    let shadows = if want.is_empty() {
        progress("opening the volumes");
        None
    } else {
        progress("making a shadow copy");
        let set = btu_vss::ShadowSet::create(&want).map_err(|e| format!("partition backup requires a shadow copy: {e}"))?;
        // A drive must have its copy; a partition without a letter
        // (Recovery) that VSS turns down is read as it is.
        if let Some((p, why)) = set
            .unsupported
            .iter()
            .find(|(p, _)| btu_scan::partitions::normalize_root(p).is_some_and(|r| !r.starts_with(r"\\")))
        {
            return Err(format!("partition backup requires a shadow copy ({p}: {why})"));
        }
        Some(set)
    };
    let taken_ns = shadows.as_ref().map(|s| s.taken_ns).or(plan.virt.as_ref().map(|v| v.taken_ns)).unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    });

    let mut opened: Vec<Opened> = Vec::new();
    for p in &plan.parts {
        let name = p.name();
        match &p.read {
            Read::Volume(v) => {
                let copy = shadows.as_ref().and_then(|set| {
                    let dev = set.shadows().iter().find(|sh| sh.volume.eq_ignore_ascii_case(&v.root))?.device.clone();
                    Some((dev, set.map(Path::new(&v.root))?))
                });
                let vss = copy.is_some();
                let (device, root) =
                    copy.unwrap_or_else(|| (btu_scan::partitions::device_path(&v.root), PathBuf::from(&v.root)));
                let ig = ignore(&v.root)?;
                let vol = partition::open_volume_source(&device, &root, p.info.clone(), &ig, all_sectors, vss, Some(taken_ns))
                    .map_err(|e| format!("{name}: {e}"))?;
                opened.push(Opened {
                    kind: PartKind::Volume,
                    disk: p.disk.clone(),
                    name,
                    src: Box::new(vol.file),
                    device: Some(device),
                    bitmap: vol.bitmap,
                    excluded: vol.excluded,
                    opts: vol.opts,
                });
            }
            Read::Virtual { file, part, offset, len } => {
                let o = plan
                    .virt
                    .as_ref()
                    .and_then(|v| v.get(file))
                    .ok_or_else(|| format!("{name}: the virtual disk wasn't opened"))?;
                match part {
                    Some(key) => {
                        let pp = o.part(key)?;
                        let ig = ignore(&p.info.mount)?;
                        let ip = crate::vdisk::image_part(o, pp, &ig, all_sectors);
                        for r in &ip.remarks {
                            progress(r);
                        }
                        let used = ip.bitmap.is_some();
                        opened.push(Opened {
                            kind: p.kind,
                            disk: p.disk.clone(),
                            name,
                            src: Box::new(ip.reader),
                            device: None,
                            bitmap: ip.bitmap,
                            excluded: ip.excluded,
                            opts: partition::ImageOptions {
                                partition: ip.info,
                                total_bytes: *len,
                                block_size: partition::DEFAULT_BLOCK_SIZE,
                                used_clusters_only: used,
                                vss: true,
                                taken_ns: Some(taken_ns),
                                ignore: ig,
                                excluded_files: ip.excluded_paths.len() as u64,
                                excluded_paths: ip.excluded_paths,
                                errors: ip.notes,
                            },
                        });
                    }
                    None => opened.push(Opened {
                        kind: p.kind,
                        disk: p.disk.clone(),
                        name,
                        src: Box::new(crate::vdisk::region(o, *offset, *len)),
                        device: None,
                        bitmap: None,
                        excluded: Vec::new(),
                        opts: partition::ImageOptions {
                            partition: p.info.clone(),
                            total_bytes: *len,
                            block_size: partition::DEFAULT_BLOCK_SIZE,
                            used_clusters_only: false,
                            vss: true,
                            taken_ns: Some(taken_ns),
                            ignore: btu_core::Ignore::new(),
                            excluded_files: 0,
                            excluded_paths: Vec::new(),
                            errors: Vec::new(),
                        },
                    }),
                }
            }
            Read::Disk { number, offset, len } => {
                let r = btu_core::disk::DiskRegion::open(*number, *offset, *len).map_err(|e| format!("{name}: {e}"))?;
                opened.push(Opened {
                    kind: p.kind,
                    disk: p.disk.clone(),
                    name,
                    src: Box::new(r),
                    device: None,
                    bitmap: None,
                    excluded: Vec::new(),
                    opts: partition::ImageOptions {
                        partition: p.info.clone(),
                        total_bytes: *len,
                        block_size: partition::DEFAULT_BLOCK_SIZE,
                        used_clusters_only: false,
                        vss: false,
                        taken_ns: Some(taken_ns),
                        ignore: btu_core::Ignore::new(),
                        excluded_files: 0,
                        excluded_paths: Vec::new(),
                        errors: Vec::new(),
                    },
                });
            }
        }
    }

    let totals: Vec<u64> = opened
        .iter()
        .map(|o| {
            let bm = o.bitmap.as_ref().filter(|_| o.opts.used_clusters_only);
            partition::kept_bytes(bm, &o.excluded, 0, o.opts.total_bytes)
        })
        .collect();
    let all: u64 = totals.iter().sum();
    let kind = if full { "full" } else { "incremental" };
    let mut b = archive.begin(compression, full, Some(taken_ns)).map_err(|e| e.to_string())?;
    let mut before = 0u64;
    let many = opened.len() > 1;
    for (o, total) in opened.iter_mut().zip(&totals) {
        let written = b.written();
        let shown = if many { format!("  {}", o.name) } else { String::new() };
        b.add(o.kind, &o.disk, &mut o.src, o.bitmap.as_ref(), &o.excluded, &o.opts, &mut |p| {
            let done = before + p.done;
            let pct = if all > 0 { (done as f64 * 100.0 / all as f64).min(100.0) } else { 0.0 };
            progress(&format!(
                "{kind}: {pct:.0}% ({} / {})  {} written{shown}",
                btu_core_human(done),
                btu_core_human(all),
                btu_core_human(written + p.stats.bytes_stored)
            ));
        })
        .map_err(|e| format!("{}: {e}", o.name))?;
        before += total;
    }
    let v = b.finish(plan.disks.clone()).map_err(|e| e.to_string())?;
    let checked = match compare {
        Some(label) => Some(
            compare_with_source(archive, &v, &mut opened, all, label, progress)
                .map_err(|e| format!("{CHECK_COMPARE}: {e}"))?,
        ),
        None => None,
    };
    // Release the shadow copies before tidying.
    drop(opened);
    drop(shadows);
    Ok((v, checked))
}

/// Verify a version just written: read the blocks it wrote back from the
/// backup disk (not the file cache), and meanwhile read the sources again
/// from the same shadow copies to check the stored data matches them.
fn compare_with_source(
    archive: &Archive,
    v: &btu_core::archive::Version,
    opened: &mut [Opened],
    all: u64,
    label: &str,
    progress: &mut dyn FnMut(&str),
) -> Result<btu_core::archive::CompareReport, String> {
    use std::sync::atomic::AtomicU64;
    let file_done = AtomicU64::new(0);
    let file_total = AtomicU64::new(0);
    let pct = |d: u64, t: u64| if t > 0 { (d as f64 * 100.0 / t as f64).min(100.0) } else { 100.0 };
    let file_pct = || pct(file_done.load(Ordering::Relaxed), file_total.load(Ordering::Relaxed));
    std::thread::scope(|s| {
        let reread = s.spawn(|| {
            archive.reread_version(v.id, true, &mut |d, t| {
                file_total.store(t, Ordering::Relaxed);
                file_done.store(d, Ordering::Relaxed);
            })
        });
        let mut r = btu_core::archive::CompareReport::default();
        let mut before = 0u64;
        for (i, o) in opened.iter_mut().enumerate() {
            let mut part_total = 0;
            let c = archive
                .compare_part(v.id, i, &mut o.src, o.bitmap.as_ref(), &o.excluded, &o.opts, &mut |d, t| {
                    part_total = t;
                    let done = before + d;
                    progress(&format!(
                        "{label}: source read again {:.0}% ({} / {}), new blocks read back from the backup file {:.0}%",
                        pct(done, all),
                        btu_core_human(done),
                        btu_core_human(all),
                        file_pct()
                    ));
                })
                .map_err(|e| format!("{}: {e}", o.name))?;
            before += part_total;
            let c = name_differing(c, o);
            // Read live (no shadow copy): Windows may write to it meanwhile
            // (the BCD hive on the EFI partition), so a difference is a change.
            r.add(if o.opts.vss { c } else { c.as_live(&o.name) });
        }
        while !reread.is_finished() {
            progress(&format!(
                "{label}: source done, new blocks read back from the backup file {:.0}%",
                file_pct()
            ));
            std::thread::sleep(Duration::from_millis(250));
        }
        let reread = reread
            .join()
            .map_err(|_| "reading the backup file back crashed".to_string())?
            .map_err(|e| e.to_string())?;
        let bytes = r.bytes;
        r.add(reread);
        r.bytes = bytes;
        Ok(r)
    })
}

/// Say which files hold each block of `c` that differs, as the volume
/// `o` reads sees them, so a failed compare points at what changed.
fn name_differing(mut c: btu_core::archive::CompareReport, o: &Opened) -> btu_core::archive::CompareReport {
    let Some(device) = o.device.as_deref() else { return c };
    let (cs, fao) = o
        .bitmap
        .as_ref()
        .map_or((u64::from(o.opts.partition.cluster_size), 0), |b| (b.cluster_size, b.file_area_offset));
    let block = u64::from(o.opts.block_size.max(4096));
    for (i, &at) in c.differing.iter().enumerate() {
        let Some(line) = c.problems.get_mut(i) else { break };
        match partition::files_at(device, cs, fao, at, at + block) {
            Ok(names) if names.is_empty() => line.push_str(" (no file there)"),
            Ok(names) => {
                let more = names.len().saturating_sub(5);
                let mut list = names.into_iter().take(5).collect::<Vec<_>>().join(", ");
                if more > 0 {
                    list.push_str(&format!(" and {more} more"));
                }
                line.push_str(&format!(" (in {list})"));
            }
            Err(e) => line.push_str(&format!(" (could not tell which files are there: {e})")),
        }
    }
    c
}

/// A short name for what a partition job backs up.
pub fn plan_name(plan: &crate::diskplan::Plan) -> String {
    use btu_core::archive::PartKind;
    let mut names: Vec<String> = plan
        .disks
        .iter()
        .map(|d| if d.bus == "Virtual disk" { d.model.clone() } else { format!("Disk {}", d.number) })
        .collect();
    for p in &plan.parts {
        let virt = matches!(p.read, crate::diskplan::Read::Virtual { part: Some(_), .. });
        if (p.kind == PartKind::Volume || virt) && !plan.disks.iter().any(|d| d.id == p.disk) {
            names.push(p.name());
        }
    }
    names.join(", ")
}

fn run_partition(
    store: &Store,
    job: &Job,
    shared: &crate::config::SkipList,
    progress: Progress,
) -> Result<Outcome, String> {
    let plan = crate::diskplan::plan_with(&job.sources, job.hyperv)?;
    let name = plan_name(&plan);
    let path = job.backup_file();
    if let Some(p) = crate::diskplan::holding(&plan, &path) {
        return Err(format!("the backup file {} is on {p}, which this job backs up", path.display()));
    }
    let mut archive = job.open_for_backup().map_err(|e| e.to_string())?;
    let leftover = archive.leftover_bytes();
    let full = full_due(job, archive.versions()) || !archive.can_add_incremental();
    let kind = if full { "full" } else { "incremental" };
    if leftover > 0 {
        progress(&format!(
            "discarding {} left by an interrupted backup: it can't be used",
            btu_core_human(leftover)
        ));
    }
    progress(&format!("{kind} backup of {name}"));
    let checks = Checks::of(store, job);
    let compare_label = checks.first_label();
    let (v, compared) = back_up_plan(
        &mut archive,
        &plan,
        &|root| job.ignore_with(root, shared).map_err(|e| e.to_string()),
        job.image_all_sectors,
        job.compression.unwrap_or(Compression::DEFAULT),
        full,
        job.compare_source.then_some(compare_label.as_str()),
        progress,
    )?;
    let s = partition::ImageStats {
        bytes_stored: v.added_bytes,
        excluded_bytes: v.excluded_bytes,
        ..Default::default()
    };

    let files = archive.files_of(v.id);
    let pieces = if files.len() > 1 { format!(" ({} pieces)", files.len()) } else { String::new() };
    let mut parts = vec![format!(
        "{name}: {kind} backup {}, {} of data, {} written to {}{pieces}",
        v.id,
        btu_core_human(v.data_bytes),
        btu_core_human(s.bytes_stored),
        files[0].display()
    )];
    if s.excluded_bytes > 0 {
        parts[0].push_str(&format!(", {} excluded", btu_core_human(s.excluded_bytes)));
    }
    if leftover > 0 {
        parts.push(format!("discarded {} left by an interrupted backup", btu_core_human(leftover)));
    }
    if let Some(v) = &plan.virt {
        parts.push(v.copy.clone());
    }
    let mut failed = Vec::new();
    match compared {
        Some(c) if c.ok() => {
            let m = format!("backup {} verified against the source ({})", v.id, btu_core_human(c.bytes));
            let _ = store.record_check(&job.name, CheckKind::Source, true, &m);
            parts.push(format!("verified against the source ({})", btu_core_human(c.bytes)));
            if c.changed > 0 {
                parts.push(c.changed_note());
            }
        }
        Some(c) => {
            let m = format!("{CHECK_COMPARE} FAILED: {} blocks differ: {}", c.different, c.problems.join("; "));
            let _ = store.record_check(&job.name, CheckKind::Source, false, &format!("backup {}: {m}", v.id));
            failed.push(m)
        }
        None => {}
    }

    if !job.retention.is_empty() {
        progress("removing old backups");
        let n = archive
            .apply_retention(&job.retention.policy())
            .map_err(|e| e.to_string())?;
        if n > 0 {
            parts.push(format!("removed {n} old {}", if n == 1 { "backup" } else { "backups" }));
            // Rewrite the file once a quarter of it is unused.
            let unused = archive.unused_bytes().map_err(|e| e.to_string())?;
            if unused * 4 > archive.file_bytes() {
                progress("shrinking the backup file");
                match archive.compact(&mut |d, t| {
                    if d % 512 == 0 || d == t {
                        progress(&format!("shrinking the backup file: {d} of {t} blocks"))
                    }
                }) {
                    Ok(freed) => parts.push(format!("freed {}", btu_core_human(freed))),
                    Err(e) => failed.push(format!("shrinking the backup file: {e}")),
                }
            }
        }
    }

    let check_full = checks.full();
    if checks.file.is_some() {
        let label = checks.file_label();
        if check_full {
            progress(&format!("{label}: re-reading every block of every backup in the file"));
        } else {
            progress(&format!("{label}: reading every backup's block map"));
        }
        match archive.verify(check_full, &mut |d, t| {
            if d % 512 == 0 || d == t {
                progress(&format!("{label}: re-reading, {}", blocks_done(d, t)));
            }
        }) {
            Ok(r) if r.ok() => {
                let kind = if check_full { CheckKind::Full } else { CheckKind::Quick };
                if let Err(e) = store.record_check(&job.name, kind, true, &crate::dest::archive_check_words(&r)) {
                    progress(&format!("could not save the check time: {e}"));
                }
                if check_full {
                    parts.push(format!("{CHECK_FULL} OK ({} blocks re-read)", r.blocks));
                } else {
                    parts.push(format!("{CHECK_QUICK} OK"));
                }
            }
            Ok(r) => {
                let m = format!(
                    "{} FAILED: {}",
                    if check_full { CHECK_FULL } else { CHECK_QUICK },
                    r.problems.join("; ")
                );
                let kind = if check_full { CheckKind::Full } else { CheckKind::Quick };
                let _ = store.record_check(&job.name, kind, false, &m);
                failed.push(m)
            }
            Err(e) => failed.push(format!("{}: {e}", if check_full { CHECK_FULL } else { CHECK_QUICK })),
        }
    }

    if failed.is_empty() {
        Ok(Outcome::new(parts.join("; "), 0, &v.errors, "read"))
    } else {
        parts.extend(failed);
        Err(parts.join("; "))
    }
}

/// Whether the next partition backup must be a full one: the first, or
/// `full_every` backups since the last full.
pub fn full_due(job: &Job, versions: &[btu_core::archive::Version]) -> bool {
    let fulls: Vec<bool> = versions.iter().map(|v| v.full).collect();
    full_due_after(job, &fulls)
}

/// [`full_due`] from whether each backup in the file, oldest first, is a
/// full one.
pub fn full_due_after(job: &Job, fulls: &[bool]) -> bool {
    let since_full = fulls.iter().rev().take_while(|f| !**f).count() as u32;
    match fulls.last() {
        None => true,
        Some(_) if job.full_every == 0 => false,
        Some(_) => since_full + 1 >= job.full_every,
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

/// Keep what reading the copies back after a plain-folder or mirror run
/// found, as the job's check against the source.
fn record_copies(store: &Store, job: &Job, checked: u64, errors: &[String]) {
    let ok = errors.is_empty();
    let m = if ok {
        format!("{checked} copies read back, same as the source")
    } else {
        let first: Vec<_> = errors.iter().take(3).cloned().collect();
        format!("{checked} copies read back; {} errors: {}", errors.len(), first.join("; "))
    };
    let _ = store.record_check(&job.name, CheckKind::Source, ok, &m);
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
    checks: &Checks,
    repo: &mut Repo,
    compared: &std::collections::HashSet<btu_core::snapshot::ChunkId>,
    progress: Progress,
) -> Result<Option<String>, String> {
    if checks.file.is_none() {
        return Ok(None);
    }
    let full = checks.full();
    let label = checks.file_label();
    if full {
        progress(&format!("{label}: re-reading every stored chunk of every snapshot"));
    } else {
        progress(&format!("{label}: checking that every snapshot's data is there"));
    }
    let r = verify::verify_except(repo, full, compared, &mut |done, total| {
        if done % 256 == 0 || done == total {
            progress(&format!("{label}: re-reading, {}", blocks_done(done as u64, total as u64)));
        }
    })
    .map_err(|e| format!("{}: {e}", if full { CHECK_FULL } else { CHECK_QUICK }))?;
    let kind = if full { CheckKind::Full } else { CheckKind::Quick };
    let _ = store.record_check(&job.name, kind, r.ok(), &crate::dest::repo_check_words(&r));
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
            "{} FAILED: {}; run 'btu verify \"{}\" --full' for details",
            if full { CHECK_FULL } else { CHECK_QUICK },
            bad.join(", "),
            job.destination
        ));
    }
    if full {
        Ok(Some(format!("{CHECK_FULL} OK ({} chunks re-read)", r.stored)))
    } else {
        Ok(Some(format!("{CHECK_QUICK} OK")))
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
            folders.push(j.dest_path().to_string_lossy().into_owned());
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

    fn snap(source: &str, ignore: btu_core::Ignore) -> btu_core::Snapshot {
        btu_core::Snapshot {
            time: 0,
            time_ns: 0,
            host: std::env::var("COMPUTERNAME").unwrap_or_default(),
            source: source.into(),
            vss: false,
            partition: None,
            image: None,
            files: 0,
            dirs: 0,
            bytes: 0,
            excluded: 0,
            ignore,
            errors: Vec::new(),
            restored: Vec::new(),
            entries: Vec::new(),
        }
    }

    #[test]
    fn files_picked_inside_a_virtual_disk_own_their_snapshots() {
        // Nothing here exists: ownership comes from the recorded rules.
        let root = r"Z:\vm\guest.vhdx\p2\root";
        let sources = vec![format!(r"{root}\a.md"), format!(r"{root}\b.py")];
        let own = super::own_snapshots(&sources);
        let mut picked = btu_core::Ignore::new();
        picked.add("*.tmp").unwrap();
        picked.only(&["A.md".into(), "b.py".into()]);
        assert!(own(&snap(root, picked)));
        let mut other = btu_core::Ignore::new();
        other.only(&["c.txt".into()]);
        assert!(!own(&snap(root, other)), "another job's picked files");
        assert!(!own(&snap(root, btu_core::Ignore::new())), "the whole folder: another job's");
        assert!(own(&snap(&sources[0], btu_core::Ignore::new())), "a source itself");
    }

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

//! What a job's destination holds: whether it can be reached, the backup
//! files on it, every version kept there, and when they were last checked.
//! Also checks, deletes versions and gives their space back.
//!
//! Everything here touches the destination, which can be a slow or gone
//! network share: call it off the UI thread.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use btu_core::archive::{Archive, Version};
use btu_core::{Repo, forget, verify};

use crate::config::{CheckKind, Job, Kind, Store};
use crate::{folders, fsutil, mirror, runner};

/// A file or folder the backups live in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub path: PathBuf,
    pub exists: bool,
    pub dir: bool,
    pub bytes: Option<u64>,
    /// Unix seconds.
    pub modified: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// A partition backup holding every block itself.
    Full,
    /// A partition backup that adds the blocks changed since the one
    /// before (it still restores on its own).
    Incremental,
    /// A snapshot in a repository.
    Snapshot,
    /// A dated plain-folder version.
    Folder,
    /// Files a mirror or sync replaced or deleted, kept in `.btu-deleted`.
    Undo,
}

impl ItemKind {
    pub fn word(self) -> &'static str {
        match self {
            ItemKind::Full => "Full",
            ItemKind::Incremental => "Incremental",
            ItemKind::Snapshot => "Snapshot",
            ItemKind::Folder => "Folder",
            ItemKind::Undo => "Replaced files",
        }
    }
}

/// One version on the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// What [`delete`] takes: the archive's version number, the snapshot
    /// id, or the folder name.
    pub id: String,
    /// Unix seconds, when the backup started.
    pub time: u64,
    pub kind: ItemKind,
    /// What it holds: parts of a partition backup, a snapshot's folder.
    pub holds: String,
    /// Bytes of data it restores.
    pub data: Option<u64>,
    /// Bytes this version added to the destination.
    pub added: Option<u64>,
    pub files: Option<u64>,
    /// Files it could not read when it was made.
    pub errors: usize,
    pub path: Option<PathBuf>,
    /// Partition backups: the drive roots (`C:\`) of the partitions in it,
    /// as they were when it was made.
    pub mounts: Vec<String>,
}

impl Item {
    /// The short id shown.
    pub fn short(&self) -> &str {
        match self.kind {
            ItemKind::Snapshot => &self.id[..self.id.len().min(12)],
            _ => &self.id,
        }
    }
}

/// A look at one job's destination.
#[derive(Debug, Clone, Default)]
pub struct Inspect {
    pub job: String,
    pub destination: String,
    /// The destination (or the drive or share it is on) answers.
    pub reachable: bool,
    /// Why it isn't, or what is wrong with what is there.
    pub problem: Option<String>,
    pub network: bool,
    /// Free and total bytes where the backups are.
    pub space: Option<(u64, u64)>,
    /// The backup file or folder(s).
    pub files: Vec<FileInfo>,
    /// Bytes the backups take on the destination, when known.
    pub stored: Option<u64>,
    /// Bytes no version uses any more, which [`reclaim`] gives back.
    pub unused: Option<u64>,
    /// Oldest first.
    pub items: Vec<Item>,
    /// Snapshots of other jobs (or computers) in a shared repository.
    pub others: usize,
    /// Unix seconds, when it was looked at, and how long it took.
    pub at: u64,
    pub took_ms: u64,
}

/// Look at `job`'s destination.
pub fn inspect(job: &Job) -> Inspect {
    let started = Instant::now();
    let mut r = Inspect {
        job: job.name.clone(),
        destination: job.destination.clone(),
        network: is_network(&job.destination),
        at: runner::now(),
        ..Default::default()
    };
    // A drive named by serial number or label: the one that has it now.
    let job = &match job.resolved() {
        Ok(j) => j,
        Err(e) => {
            r.problem = Some(e);
            r.took_ms = started.elapsed().as_millis() as u64;
            return r;
        }
    };
    let dest = Path::new(&job.destination);
    r.space = btu_scan::drives::space(&job.destination);
    r.reachable = r.space.is_some() || dest.exists();
    if !r.reachable {
        r.problem = Some(format!("{} can't be reached", root_of(&job.destination)));
        r.took_ms = started.elapsed().as_millis() as u64;
        return r;
    }
    let res = match job.kind {
        Kind::Partition => inspect_archive(job, &mut r),
        Kind::Versioned => inspect_repo(job, &mut r),
        Kind::Folders => inspect_folders(job, &mut r),
        Kind::Mirror | Kind::Update | Kind::Sync => inspect_mirror(job, &mut r),
        Kind::Git => inspect_git(job, &mut r),
    };
    if let Err(e) = res {
        r.problem = Some(e);
    }
    r.took_ms = started.elapsed().as_millis() as u64;
    r
}

fn file_info(path: &Path) -> FileInfo {
    let m = fs::metadata(path).ok();
    FileInfo {
        path: path.to_path_buf(),
        exists: m.is_some(),
        dir: m.as_ref().is_some_and(|m| m.is_dir()),
        bytes: m.as_ref().filter(|m| m.is_file()).map(|m| m.len()),
        modified: m
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs()),
    }
}

fn inspect_archive(job: &Job, r: &mut Inspect) -> Result<(), String> {
    let path = job.backup_file();
    let f = file_info(&path);
    let exists = f.exists;
    let a = match Archive::open(&path) {
        Ok(a) => a,
        Err(_) if !exists => {
            r.files.push(f);
            return Err("no backup file yet".into());
        }
        Err(e) => {
            r.files.push(f);
            return Err(e.to_string());
        }
    };
    // The single file, then each split backup's files.
    if exists {
        r.files.push(f);
    }
    for v in a.versions().iter().filter(|v| a.is_split(v.id)) {
        r.files.extend(a.files_of(v.id).iter().map(|p| file_info(p)));
    }
    r.stored = Some(a.file_bytes());
    r.unused = a.unused_bytes().ok();
    r.items = a.versions().iter().map(archive_item).collect();
    Ok(())
}

fn archive_item(v: &Version) -> Item {
    let mut names: Vec<String> = v
        .parts
        .iter()
        .filter(|p| p.kind != btu_core::archive::PartKind::Gap)
        .map(|p| p.name())
        .collect();
    names.dedup();
    let disks = v.whole_disks().count();
    let holds = if disks > 0 {
        format!("{} {}: {}", disks, if disks == 1 { "disk" } else { "disks" }, names.join(", "))
    } else {
        names.join(", ")
    };
    Item {
        id: v.id.to_string(),
        time: v.time,
        kind: if v.full { ItemKind::Full } else { ItemKind::Incremental },
        holds,
        data: Some(v.data_bytes),
        added: Some(v.added_bytes),
        files: None,
        errors: v.errors.len(),
        path: None,
        mounts: v
            .parts
            .iter()
            .filter(|p| p.kind != btu_core::archive::PartKind::Gap)
            .filter_map(|p| btu_scan::partitions::normalize_root(&p.partition.mount))
            .filter(|m| !m.starts_with(r"\\"))
            .collect(),
    }
}

fn inspect_repo(job: &Job, r: &mut Inspect) -> Result<(), String> {
    let dest = Path::new(&job.destination);
    r.files.push(file_info(dest));
    if !dest.join("config").is_file() {
        return Err("no repository yet".into());
    }
    let repo = Repo::open(dest).map_err(|e| e.to_string())?;
    let snaps = repo.snapshots().map_err(|e| e.to_string())?;
    let own = runner::own_snapshots(&job.sources);
    for (id, s) in &snaps {
        if !own(s) {
            r.others += 1;
            continue;
        }
        r.items.push(Item {
            id: id.clone(),
            time: s.time,
            kind: ItemKind::Snapshot,
            holds: s.source.clone(),
            data: Some(s.bytes),
            added: None,
            files: Some(s.files),
            errors: s.errors.len(),
            path: None,
            mounts: Vec::new(),
        });
    }
    r.stored = Some(tree_bytes(dest));
    Ok(())
}

fn inspect_folders(job: &Job, r: &mut Inspect) -> Result<(), String> {
    let dest = Path::new(&job.destination);
    r.files.push(file_info(dest));
    for v in folders::list(dest, &job.name) {
        r.items.push(Item {
            id: v.name.clone(),
            time: v.time,
            kind: ItemKind::Folder,
            holds: job.sources.join(", "),
            data: None,
            added: None,
            files: None,
            errors: 0,
            path: Some(v.path),
            mounts: Vec::new(),
        });
    }
    if r.items.is_empty() {
        return Err("no versions yet".into());
    }
    Ok(())
}

fn inspect_git(job: &Job, r: &mut Inspect) -> Result<(), String> {
    let dest = Path::new(&job.destination);
    r.files.push(file_info(dest));
    let mut stored = 0;
    for s in btu_git::sets(dest) {
        stored += s.bytes;
        let mut holds = format!("{} copied, {} unchanged", s.copied, s.unchanged);
        if s.failed > 0 {
            holds.push_str(&format!(", {} failed", s.failed));
        }
        r.items.push(Item {
            id: s.name.clone(),
            time: s.time,
            kind: ItemKind::Folder,
            holds,
            data: Some(s.bytes),
            added: Some(s.bytes),
            files: Some(s.files as u64),
            errors: s.failed,
            path: Some(s.path),
            mounts: Vec::new(),
        });
    }
    r.stored = Some(stored);
    if r.items.is_empty() {
        return Err("no backups yet".into());
    }
    Ok(())
}

fn inspect_mirror(job: &Job, r: &mut Inspect) -> Result<(), String> {
    let dest = Path::new(&job.destination);
    r.files.push(file_info(dest));
    if !dest.is_dir() {
        return Err("no copy yet".into());
    }
    for (name, time, path) in mirror::undo_folders(dest) {
        let (files, bytes) = count_tree(&path);
        r.items.push(Item {
            id: name,
            time,
            kind: ItemKind::Undo,
            holds: String::new(),
            data: Some(bytes),
            added: Some(bytes),
            files: Some(files),
            errors: 0,
            path: Some(path),
            mounts: Vec::new(),
        });
    }
    r.items.sort_by_key(|i| i.time);
    Ok(())
}

fn is_network(dest: &str) -> bool {
    let d = dest.trim();
    if d.starts_with(r"\\") && !d.starts_with(r"\\?\") && !d.starts_with(r"\\.\") {
        return true;
    }
    d.len() >= 2
        && d.as_bytes()[1] == b':'
        && btu_scan::drives::info(format!("{}\\", &d[..2])).kind == btu_scan::drives::DriveKind::Network
}

/// The drive or share a path is on: `T:\` or `\\server\share`.
pub fn root_of(dest: &str) -> String {
    let d = dest.trim();
    if let Some(rest) = d.strip_prefix(r"\\") {
        let mut it = rest.split('\\');
        return format!(r"\\{}\{}", it.next().unwrap_or(""), it.next().unwrap_or(""));
    }
    if d.len() >= 2 && d.as_bytes()[1] == b':' {
        return format!("{}\\", &d[..2]);
    }
    d.to_string()
}

/// Bytes of every file under `root`.
fn tree_bytes(root: &Path) -> u64 {
    count_tree(root).1
}

/// Files and bytes under `root`.
fn count_tree(root: &Path) -> (u64, u64) {
    let mut s = Walk::default();
    walk(root, false, &AtomicBool::new(false), &mut s, &mut |_| {});
    (s.files, s.bytes)
}

#[derive(Default)]
struct Walk {
    files: u64,
    bytes: u64,
    errors: Vec<String>,
}

/// Go through every file under `root`; with `read`, read each to its end.
fn walk(root: &Path, read: bool, cancel: &AtomicBool, s: &mut Walk, progress: &mut dyn FnMut(&Walk)) {
    let mut stack = vec![root.to_path_buf()];
    let mut buf = if read { vec![0u8; 1 << 20] } else { Vec::new() };
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                s.errors.push(format!("{}: {e}", dir.display()));
                continue;
            }
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(t) = e.file_type() else { continue };
            if t.is_symlink() {
                continue;
            }
            if t.is_dir() {
                stack.push(p);
                continue;
            }
            match e.metadata() {
                Ok(m) => {
                    s.files += 1;
                    s.bytes += m.len();
                }
                Err(err) => {
                    s.errors.push(format!("{}: {err}", p.display()));
                    continue;
                }
            }
            if read && let Err(err) = read_all(&p, &mut buf) {
                s.errors.push(format!("{}: {err}", p.display()));
            }
            if s.files.is_multiple_of(200) {
                progress(s);
            }
        }
    }
}

fn read_all(p: &Path, buf: &mut [u8]) -> std::io::Result<()> {
    let mut f = fs::File::open(p)?;
    while f.read(buf)? > 0 {}
    Ok(())
}

/// The words a partition backup check is kept with.
pub fn archive_check_words(r: &btu_core::archive::VerifyReport) -> String {
    if r.ok() {
        format!(
            "{} {}, {} blocks{}",
            r.versions,
            if r.versions == 1 { "backup" } else { "backups" },
            r.blocks,
            if r.full { " re-read" } else { "" }
        )
    } else {
        format!("FAILED: {}", r.problems.join("; "))
    }
}

/// The words a repository check is kept with.
pub fn repo_check_words(r: &verify::Report) -> String {
    let mut s = format!(
        "{} snapshots, {} chunks{}",
        r.snapshots,
        r.referenced,
        if r.full { " re-read" } else { "" }
    );
    if !r.ok() {
        s = format!(
            "FAILED: {} missing, {} damaged, {} unreadable snapshots ({s})",
            r.missing.len() + r.missing_images.len(),
            r.damaged.len() + r.damaged_images.len(),
            r.bad_snapshots.len()
        );
    }
    s
}

/// Check `job`'s destination: quick (everything the backups need is there
/// and can be read) or full (every stored byte read back; for a repository
/// or partition backup, checked against its hash). The outcome is kept
/// (see [`Store::record_check`]) and returned.
pub fn check(
    store: &Store,
    job: &Job,
    full: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<String, String> {
    let kind = if full { CheckKind::Full } else { CheckKind::Quick };
    let job = &job.resolved()?;
    let dest = Path::new(&job.destination);
    let outcome: Result<String, String> = match job.kind {
        Kind::Partition => (|| {
            let a = Archive::open(&job.backup_file()).map_err(|e| e.to_string())?;
            let r = a
                .verify(full, &mut |d, n| {
                    if d % 256 == 0 || d == n {
                        progress(format!("{d} of {n} blocks"))
                    }
                })
                .map_err(|e| e.to_string())?;
            let w = archive_check_words(&r);
            if r.ok() { Ok(w) } else { Err(w) }
        })(),
        Kind::Versioned => (|| {
            let mut repo = Repo::open(dest).map_err(|e| e.to_string())?;
            let r = verify::verify(&mut repo, full, &mut |d, n| progress(format!("{d} of {n} chunks")))
                .map_err(|e| e.to_string())?;
            let w = repo_check_words(&r);
            if r.ok() { Ok(w) } else { Err(w) }
        })(),
        // Every backup folder against its SHA256SUMS.txt.
        Kind::Git => {
            let sets = btu_git::sets(dest);
            if sets.is_empty() {
                Err(format!("{}: no backups there", dest.display()))
            } else {
                let mut bad = Vec::new();
                let (mut files, mut bytes) = (0usize, 0u64);
                let n = sets.len();
                for (i, s) in sets.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let name = s.name.clone();
                    match btu_git::check_set(&s.path, full, &mut |m| progress(format!("{name} ({} of {n}): {m}", i + 1))) {
                        Ok(_) => {
                            files += s.files;
                            bytes += s.bytes;
                        }
                        Err(e) => bad.push(format!("{}: {e}", s.name)),
                    }
                }
                let w = format!(
                    "{n} backups, {files} files, {}{}",
                    btu_scan::human_bytes(bytes),
                    if full { " re-hashed" } else { "" }
                );
                if bad.is_empty() { Ok(w) } else { Err(format!("FAILED: {}", bad.join("; "))) }
            }
        }
        Kind::Folders | Kind::Mirror | Kind::Update | Kind::Sync => {
            let roots: Vec<PathBuf> = if job.kind == Kind::Folders {
                folders::list(dest, &job.name).into_iter().map(|v| v.path).collect()
            } else {
                vec![dest.to_path_buf()]
            };
            if roots.is_empty() || !roots[0].is_dir() {
                Err(format!("{}: nothing there", dest.display()))
            } else {
                let mut s = Walk::default();
                for r in &roots {
                    walk(r, full, cancel, &mut s, &mut |w| {
                        progress(format!("{} files, {}", w.files, btu_scan::human_bytes(w.bytes)))
                    });
                }
                let mut w = format!(
                    "{} {}, {} files, {}{}",
                    roots.len(),
                    if job.kind == Kind::Folders { "versions" } else { "folder" },
                    s.files,
                    btu_scan::human_bytes(s.bytes),
                    if full { " read" } else { "" }
                );
                if s.errors.is_empty() {
                    Ok(w)
                } else {
                    w = format!(
                        "FAILED: {} unreadable ({w}): {}",
                        s.errors.len(),
                        s.errors.iter().take(5).cloned().collect::<Vec<_>>().join("; ")
                    );
                    Err(w)
                }
            }
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return Err("check stopped".into());
    }
    let (ok, words) = match &outcome {
        Ok(w) => (true, w.as_str()),
        Err(w) => (false, w.as_str()),
    };
    store.record_check(&job.name, kind, ok, words)?;
    outcome
}

/// Delete versions `ids` (see [`Item::id`]) from `job`'s destination. A
/// partition backup's space is only given back by [`reclaim`]; a
/// repository is pruned at once.
pub fn delete(job: &Job, ids: &[String]) -> Result<String, String> {
    if ids.is_empty() {
        return Err("nothing chosen".into());
    }
    let job = &job.resolved()?;
    let n = ids.len();
    let words = |n: usize| if n == 1 { "version" } else { "versions" };
    match job.kind {
        Kind::Partition => {
            let nums: Vec<u32> = ids
                .iter()
                .map(|i| i.parse().map_err(|_| format!("'{i}' is not a backup number")))
                .collect::<Result<_, _>>()?;
            let mut a = job.open_for_backup().map_err(|e| e.to_string())?;
            let gone = a.forget(&nums).map_err(|e| e.to_string())?;
            let unused = a.unused_bytes().unwrap_or(0);
            Ok(format!(
                "Deleted {gone} {}; {} can be reclaimed",
                words(gone),
                btu_scan::human_bytes(unused)
            ))
        }
        Kind::Versioned => {
            let dest = Path::new(&job.destination);
            let mut repo = Repo::open(dest).map_err(|e| e.to_string())?;
            let own = runner::own_snapshots(&job.sources);
            {
                let _lock = repo.lock("forget").map_err(|e| e.to_string())?;
                let snaps = repo.snapshots().map_err(|e| e.to_string())?;
                for id in ids {
                    match snaps.iter().find(|(s, _)| s == id) {
                        Some((_, s)) if own(s) => repo.delete_snapshot(id).map_err(|e| e.to_string())?,
                        Some(_) => return Err(format!("snapshot {} is not this job's", &id[..12.min(id.len())])),
                        None => return Err(format!("no snapshot {}", &id[..12.min(id.len())])),
                    }
                }
            }
            repo.log(&format!("deleted {n} snapshots by hand"));
            let p = forget::prune(&mut repo, false, &mut |_, _| {}).map_err(|e| e.to_string())?;
            Ok(format!("Deleted {n} {}, freed {}", words(n), btu_scan::human_bytes(p.bytes_freed)))
        }
        Kind::Folders | Kind::Mirror | Kind::Update | Kind::Sync | Kind::Git => {
            let dest = Path::new(&job.destination);
            let known: Vec<(String, PathBuf)> = if job.kind == Kind::Git {
                // A later backup may name a deleted one as holding an
                // unchanged repo; the next run then copies that repo again.
                btu_git::sets(dest).into_iter().map(|s| (s.name, s.path)).collect()
            } else if job.kind == Kind::Folders {
                folders::list(dest, &job.name).into_iter().map(|v| (v.name, v.path)).collect()
            } else {
                mirror::undo_folders(dest).into_iter().map(|(n, _, p)| (n, p)).collect()
            };
            let mut errors = Vec::new();
            let mut gone = 0;
            for id in ids {
                match known.iter().find(|(name, _)| name == id) {
                    Some((_, p)) => match fsutil::remove_tree(p) {
                        Ok(()) => gone += 1,
                        Err(e) => errors.push(e),
                    },
                    None => errors.push(format!("no version {id}")),
                }
            }
            if !matches!(job.kind, Kind::Folders | Kind::Git) {
                // Leave no empty bin behind.
                let _ = fs::remove_dir(dest.join(fsutil::RESERVED[0]));
            }
            if errors.is_empty() {
                Ok(format!("Deleted {gone} {}", words(gone)))
            } else {
                Err(format!("Deleted {gone} of {n}: {}", errors.join("; ")))
            }
        }
    }
}

/// Give back the space deleted versions left: rewrite a partition backup
/// file without it, or prune a repository.
pub fn reclaim(job: &Job, progress: &mut dyn FnMut(String)) -> Result<String, String> {
    let job = &job.resolved()?;
    match job.kind {
        Kind::Partition => {
            let mut a = job.open_for_backup().map_err(|e| e.to_string())?;
            let freed = a
                .compact(&mut |d, t| {
                    if d % 512 == 0 || d == t {
                        progress(format!("{d} of {t} blocks"))
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(format!("Freed {}", btu_scan::human_bytes(freed)))
        }
        Kind::Versioned => {
            let mut repo = Repo::open(Path::new(&job.destination)).map_err(|e| e.to_string())?;
            let p = forget::prune(&mut repo, false, &mut |d, t| progress(format!("{d} of {t}")))
                .map_err(|e| e.to_string())?;
            Ok(format!("Freed {}", btu_scan::human_bytes(p.bytes_freed)))
        }
        _ => Err("nothing to reclaim".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots() {
        assert_eq!(root_of(r"T:\backups\x.btu"), r"T:\");
        assert_eq!(root_of(r"\\nas\share\b"), r"\\nas\share");
        assert!(is_network(r"\\nas\share\b"));
        assert!(!is_network(r"\\?\C:\x"));
    }
}

//! Git repository backups: every bare repository in a git server folder
//! and every GitHub repository the signed-in GitHub CLI user owns, copied
//! as two files each:
//!
//! - `<repo>_<branch>_<commit>.zip`: the files of the default branch's
//!   latest commit;
//! - `<repo>_full-history.bundle`: every branch, tag and commit
//!   (`git clone x.bundle` restores a working repository).
//!
//! Each run makes one dated folder in the destination:
//!
//! ```text
//! <dest>\<yyyy-MM-dd_HHmmss>\local-server\<repo>\...
//! <dest>\<yyyy-MM-dd_HHmmss>\local-server\_server-scripts.zip   loose files next to the repos
//! <dest>\<yyyy-MM-dd_HHmmss>\loose-backups\...                  <server>\loose-backups, as it is
//! <dest>\<yyyy-MM-dd_HHmmss>\github\<repo>\...
//! <dest>\<yyyy-MM-dd_HHmmss>\manifest.csv, size-report.txt, README-RESTORE.txt,
//!                            SHA256SUMS.txt, backup-log.txt
//! ```
//!
//! Only what changed since its last backup is copied: a fingerprint of
//! every branch and tag tip (GitHub's read with `ls-remote`, so unchanged
//! repos are never downloaded) is compared with the one in the newest
//! manifest that has the repo. An unchanged repo gets a manifest row
//! naming the folder that holds its copy. The folder is written as
//! `<name>.partial` and renamed once every file is hashed and checked.
//!
//! The layout and the manifest are those of the PowerShell script this
//! replaces, so its backups count as earlier backups here and the other
//! way round.

pub mod cmd;
pub mod manifest;
pub mod sha;
pub mod size;
pub mod zip;

use std::collections::HashMap;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub use manifest::Row;

/// The job source that stands for "every GitHub repository I own".
pub const GITHUB: &str = "github:";
/// The folder in a git server folder whose contents are copied as they are.
pub const LOOSE_DIR: &str = "loose-backups";
/// `Source` values in the manifest, and the folders they go in.
pub const FROM_SERVER: &str = "local-server";
pub const FROM_GITHUB: &str = "github";
const SCRIPTS: &str = "_server-scripts";
const LOOSE: &str = "_loose-backups";
const SUMS: &str = "SHA256SUMS.txt";
const LOG: &str = "backup-log.txt";
const PARTIAL: &str = ".partial";

/// Is this job source the GitHub one?
pub fn is_github(source: &str) -> bool {
    source.trim().eq_ignore_ascii_case(GITHUB)
}

/// `1.5 GB`, as the reports write sizes.
pub fn fmt_size(b: u64) -> String {
    let f = b as f64;
    const K: f64 = 1024.0;
    if f >= K * K * K * K {
        format!("{:.2} TB", f / (K * K * K * K))
    } else if f >= K * K * K {
        format!("{:.2} GB", f / (K * K * K))
    } else if f >= K * K {
        format!("{:.1} MB", f / (K * K))
    } else if f >= K {
        format!("{:.0} KB", f / K)
    } else {
        format!("{b} B")
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A backup folder's name for a moment: `2026-12-08_101500`, local time.
pub fn stamp(unix: u64) -> String {
    match btu_core::time::Local::of(unix) {
        Some(l) => format!(
            "{:04}-{:02}-{:02}_{:02}{:02}{:02}",
            l.year, l.month, l.day, l.hour, l.minute, l.second
        ),
        None => format!("{unix}"),
    }
}

/// Is `name` a finished backup folder's name (`yyyy-MM-dd_HHmmss`)?
pub fn is_set_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 17
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'_',
            _ => c.is_ascii_digit(),
        })
}

/// Hidden or system: left out, as Explorer and `Get-ChildItem` leave them.
fn hidden(m: &fs::Metadata) -> bool {
    m.file_attributes() & 0x6 != 0
}

/// Bytes of every file under `p` (hidden ones too).
pub fn tree_bytes(p: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_symlink() {
                continue;
            }
            if t.is_dir() {
                stack.push(e.path());
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

/// Delete a folder and everything in it, read-only files too (git makes
/// its object files read-only).
pub fn remove_tree(p: &Path) -> std::io::Result<()> {
    if fs::remove_dir_all(p).is_ok() || !p.exists() {
        return Ok(());
    }
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)?.flatten() {
            let path = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if let Ok(m) = e.metadata() {
                let mut perm = m.permissions();
                if perm.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = fs::set_permissions(&path, perm);
                }
            }
        }
    }
    fs::remove_dir_all(p)
}

// ------------------------------------------------------------------ inventory

/// A repository's default branch and its latest commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub branch: String,
    pub sha: String,
    pub short: String,
    /// `2026-11-23 16:03:43 +1300`.
    pub date: String,
    pub subject: String,
    pub branches: usize,
    /// Branches and tags.
    pub refs: usize,
}

/// The bare repository's default branch (its HEAD, or the first branch),
/// or None when it has no commits.
pub fn head(git_dir: &Path) -> Option<Head> {
    let branches: Vec<String> = cmd::git(git_dir, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .lines()
        .map(str::to_string)
        .collect();
    if branches.is_empty() {
        return None;
    }
    let mut branch = cmd::git(git_dir, &["symbolic-ref", "--short", "HEAD"])
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    if !branches.contains(&branch) {
        branch = branches[0].clone();
    }
    let log = cmd::git(git_dir, &["log", "-1", "--format=%H|%h|%ci|%s", &format!("refs/heads/{branch}")]);
    let line = log.lines().next()?.to_string();
    let p: Vec<&str> = line.splitn(4, '|').collect();
    let refs = cmd::git(git_dir, &["for-each-ref", "--format=%(refname)", "refs/heads", "refs/tags"])
        .lines()
        .filter(|l| l.starts_with("refs/"))
        .count();
    Some(Head {
        branch,
        sha: p.first().unwrap_or(&"").to_string(),
        short: p.get(1).unwrap_or(&"").to_string(),
        date: p.get(2).unwrap_or(&"").to_string(),
        subject: p.get(3).unwrap_or(&"").to_string(),
        branches: branches.len(),
        refs,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Server,
    GitHub,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Server => FROM_SERVER,
            Origin::GitHub => FROM_GITHUB,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RepoInfo {
    pub origin: Origin,
    /// The folder name without `.git`, or the GitHub repo's name.
    pub name: String,
    /// `name`, or `owner/name` on GitHub.
    pub full_name: String,
    /// Where it is on disk (server repos).
    pub git_dir: Option<PathBuf>,
    /// On disk, or GitHub's estimate.
    pub bytes: u64,
    pub private: bool,
    /// GitHub: the last push, as GitHub writes it.
    pub pushed_at: String,
    /// Server repos: the default branch's latest commit.
    pub head: Option<Head>,
}

/// Every bare repository (`*.git` folder) in the git server folder `dir`.
pub fn server_repos(dir: &Path) -> Result<Vec<RepoInfo>, String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("git server folder {}: {e}", dir.display()))?;
    let mut out: Vec<RepoInfo> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let name = file.strip_suffix(".git").or_else(|| file.strip_suffix(".GIT"))?.to_string();
            let path = e.path();
            Some(RepoInfo {
                origin: Origin::Server,
                full_name: name.clone(),
                name,
                head: head(&path),
                bytes: tree_bytes(&path),
                git_dir: Some(path),
                private: true,
                pushed_at: String::new(),
            })
        })
        .collect();
    out.sort_by_key(|r| r.name.to_lowercase());
    Ok(out)
}

/// Every repository the GitHub CLI's signed-in user owns.
pub fn github_repos() -> Result<Vec<RepoInfo>, String> {
    if !cmd::found("gh") {
        return Err("the GitHub CLI (gh) is not installed".into());
    }
    if !cmd::run("gh", &["auth", "status"]).ok {
        return Err("the GitHub CLI is not signed in (run: gh auth login)".into());
    }
    let r = cmd::run(
        "gh",
        &["repo", "list", "--limit", "1000", "--json", "name,nameWithOwner,diskUsage,isPrivate,pushedAt"],
    );
    if !r.ok {
        return Err(format!("could not list GitHub repos: {}", r.message()));
    }
    let v: serde_json::Value =
        serde_json::from_str(&r.out).map_err(|e| format!("could not read the GitHub repo list: {e}"))?;
    let mut out: Vec<RepoInfo> = v
        .as_array()
        .ok_or("could not read the GitHub repo list")?
        .iter()
        .filter_map(|x| {
            Some(RepoInfo {
                origin: Origin::GitHub,
                name: x["name"].as_str()?.to_string(),
                full_name: x["nameWithOwner"].as_str()?.to_string(),
                git_dir: None,
                bytes: x["diskUsage"].as_u64().unwrap_or(0) * 1024,
                private: x["isPrivate"].as_bool().unwrap_or(true),
                pushed_at: x["pushedAt"].as_str().unwrap_or("").to_string(),
                head: None,
            })
        })
        .collect();
    out.sort_by_key(|r| r.name.to_lowercase());
    Ok(out)
}

// ------------------------------------------------------------------ fingerprints

/// SHA-256 of the non-empty lines, sorted, one per line.
fn text_hash(lines: impl IntoIterator<Item = String>) -> String {
    let mut v: Vec<String> = lines.into_iter().filter(|l| !l.is_empty()).collect();
    v.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
    sha::of_bytes(v.join("\n").as_bytes())
}

fn ref_lines(git_dir: &Path) -> Vec<String> {
    cmd::git(git_dir, &["for-each-ref", "--format=%(objectname)%09%(refname)", "refs/heads", "refs/tags"])
        .lines()
        .filter(|l| is_ref_line(l))
        .map(str::to_string)
        .collect()
}

fn is_ref_line(l: &str) -> bool {
    l.len() > 46 && l.as_bytes()[..40].iter().all(u8::is_ascii_hexdigit) && l[40..].starts_with("\trefs/")
}

/// Every branch and tag tip of a repo on disk; any push changes it.
pub fn repo_fingerprint(git_dir: &Path) -> String {
    text_hash(ref_lines(git_dir))
}

/// The same for a GitHub repo, read without downloading it.
pub fn github_fingerprint(full_name: &str) -> Option<String> {
    let url = format!("https://github.com/{full_name}.git");
    let mut args: Vec<&str> = cmd::GH_CREDENTIALS.to_vec();
    args.extend_from_slice(&["ls-remote", "--heads", "--tags", &url]);
    let r = cmd::run("git", &args);
    if !r.ok {
        return None;
    }
    Some(text_hash(
        r.lines().filter(|l| is_ref_line(l) && !l.ends_with("^{}")).map(str::to_string).collect::<Vec<_>>(),
    ))
}

/// A loose file under `loose-backups`.
#[derive(Debug, Clone)]
struct LooseFile {
    /// Relative to the folder, `\`-separated.
    rel: String,
    path: PathBuf,
    len: u64,
    /// Last write, in .NET ticks (100 ns since 0001-01-01, UTC).
    ticks: u64,
}

/// The git server folder's own files (scripts and notes next to the repos).
fn server_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.metadata().is_ok_and(|m| m.is_file() && !hidden(&m)))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    v
}

fn loose_files(root: &Path) -> Vec<LooseFile> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if hidden(&m) || e.file_type().is_ok_and(|t| t.is_symlink()) {
                continue;
            }
            let path = e.path();
            if m.is_dir() {
                stack.push(path);
                continue;
            }
            let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
            out.push(LooseFile {
                rel,
                path,
                len: m.len(),
                ticks: m.last_write_time() + 504_911_232_000_000_000,
            });
        }
    }
    out.sort_by_key(|f| f.rel.to_lowercase());
    out
}

fn server_files_fingerprint(files: &[PathBuf]) -> Option<String> {
    let mut lines = Vec::new();
    for f in files {
        let (h, _) = sha::of_file(f).ok()?;
        lines.push(format!(
            "{}|{}",
            f.file_name().unwrap_or_default().to_string_lossy(),
            h.to_uppercase()
        ));
    }
    Some(text_hash(lines))
}

/// Path, size and time of every file, so big dumps aren't read in full
/// just to see whether anything changed. The copy is still hashed.
fn loose_fingerprint(files: &[LooseFile]) -> String {
    text_hash(files.iter().map(|f| format!("{}|{}|{}", f.rel, f.len, f.ticks)))
}

/// The newest good copy of each repo (`source|repo`), from every earlier
/// manifest in `dest`. An UNCHANGED row points at the folder that really
/// holds the copy; rows whose folder has since been deleted don't count.
pub fn previous_backups(dest: &Path) -> HashMap<String, Row> {
    let mut found = HashMap::new();
    for set in sets_newest_first(dest) {
        let Ok(rows) = manifest::read(&set.join("manifest.csv")) else { continue };
        for row in rows {
            let key = row.key();
            if found.contains_key(&key) || row.refs_hash.is_empty() || row.backup_folder.is_empty() {
                continue;
            }
            if !matches!(row.status.as_str(), "OK" | "WARN" | "UNCHANGED") {
                continue;
            }
            if !dest.join(&row.backup_folder).is_dir() {
                continue;
            }
            found.insert(key, row);
        }
    }
    found
}

/// Finished backup folders in `dest`, newest first.
fn sets_newest_first(dest: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(String, PathBuf)> = fs::read_dir(dest)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    is_set_name(&n).then(|| (n, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|(_, p)| p).collect()
}

// ------------------------------------------------------------------ backup run

/// What one run backs up.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// The git server folder holding the bare repos.
    pub server: Option<PathBuf>,
    /// Every GitHub repo the GitHub CLI's user owns.
    pub github: bool,
    /// Also `<server>\loose-backups`.
    pub loose: bool,
    /// Copy everything, changed or not.
    pub force: bool,
    /// Only these repos (names, or owner/name on GitHub); empty: all.
    /// The server folder's own files and loose-backups only when named
    /// (`_server-scripts`, `_loose-backups`).
    pub only: Vec<String>,
}

/// What a run did.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// The backup folder made (None when nothing had changed).
    pub folder: Option<PathBuf>,
    pub rows: Vec<Row>,
    /// What went wrong outside a repo's own row (GitHub unreachable, the
    /// copy failing its check).
    pub problems: Vec<String>,
    /// Bytes written.
    pub bytes: u64,
}

impl Outcome {
    fn count(&self, status: &str) -> usize {
        self.rows.iter().filter(|r| r.status == status).count()
    }

    /// Every failure: failed repos and the run's own problems.
    pub fn failures(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .rows
            .iter()
            .filter(|r| r.status == "FAILED")
            .map(|r| format!("{}: {}", r.repo, r.notes))
            .collect();
        v.extend(self.problems.iter().cloned());
        v
    }

    /// Repos whose copy is not quite right (zip and commit differ).
    pub fn warnings(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| r.status == "WARN")
            .map(|r| format!("{}: {}", r.repo, r.notes))
            .collect()
    }

    pub fn summary(&self) -> String {
        let (ok, warn, same) = (self.count("OK"), self.count("WARN"), self.count("UNCHANGED"));
        let failed = self.failures();
        let mut s = match &self.folder {
            Some(f) => format!(
                "{} copied, {same} unchanged, {} in {}",
                ok + warn,
                fmt_size(self.bytes),
                f.file_name().unwrap_or_default().to_string_lossy()
            ),
            None => format!("nothing changed since the last backup ({same} repos)"),
        };
        if warn > 0 {
            s.push_str(&format!("; {warn} with warnings: {}", self.warnings().join("; ")));
        }
        if !failed.is_empty() {
            s = format!("{} failed: {}; {s}", failed.len(), failed.join("; "));
        }
        s
    }
}

enum What {
    Repo(RepoInfo),
    Scripts(Vec<PathBuf>),
    Loose(Vec<LooseFile>),
}

struct Work {
    source: &'static str,
    full: String,
    what: What,
    bytes: u64,
    fp: Option<String>,
    prev: Option<Row>,
    changed: bool,
    /// A repo with no branches or tags: nothing to copy.
    empty: bool,
}

/// The run's log: each line goes to the progress callback and into
/// `backup-log.txt`.
struct Log<'a> {
    lines: Vec<String>,
    progress: &'a mut dyn FnMut(&str),
}

impl Log<'_> {
    fn say(&mut self, s: impl Into<String>) {
        let s = s.into();
        (self.progress)(&s);
        self.lines.push(format!("{}  {s}", btu_core::time::format(now())));
    }
}

/// Back up what `plan` names into a new dated folder in `dest`.
pub fn backup(dest: &Path, plan: &Plan, progress: &mut dyn FnMut(&str)) -> Result<Outcome, String> {
    if !cmd::found("git") {
        return Err("git is not installed or not on PATH".into());
    }
    let mut log = Log { lines: Vec::new(), progress };
    let mut out = Outcome::default();
    let mut work: Vec<Work> = Vec::new();

    if let Some(server) = &plan.server {
        log.say(format!("reading the git server {}", server.display()));
        match server_repos(server) {
            Ok(repos) => {
                for r in repos {
                    work.push(Work {
                        source: FROM_SERVER,
                        full: r.full_name.clone(),
                        bytes: r.bytes,
                        what: What::Repo(r),
                        fp: None,
                        prev: None,
                        changed: true,
                        empty: false,
                    });
                }
                let files = server_files(server);
                if !files.is_empty() {
                    work.push(Work {
                        source: FROM_SERVER,
                        full: SCRIPTS.into(),
                        bytes: files.iter().filter_map(|f| fs::metadata(f).ok()).map(|m| m.len()).sum(),
                        what: What::Scripts(files),
                        fp: None,
                        prev: None,
                        changed: true,
                        empty: false,
                    });
                }
                if plan.loose {
                    let files = loose_files(&server.join(LOOSE_DIR));
                    if !files.is_empty() {
                        work.push(Work {
                            source: FROM_SERVER,
                            full: LOOSE.into(),
                            bytes: files.iter().map(|f| f.len).sum(),
                            what: What::Loose(files),
                            fp: None,
                            prev: None,
                            changed: true,
                            empty: false,
                        });
                    }
                }
            }
            Err(e) => out.problems.push(e),
        }
    }
    if plan.github {
        log.say("asking GitHub for your repositories");
        match github_repos() {
            Ok(repos) if repos.is_empty() => out.problems.push("GitHub returned no repositories".into()),
            Ok(repos) => {
                for r in repos {
                    work.push(Work {
                        source: FROM_GITHUB,
                        full: r.full_name.clone(),
                        bytes: r.bytes,
                        what: What::Repo(r),
                        fp: None,
                        prev: None,
                        changed: true,
                        empty: false,
                    });
                }
            }
            Err(e) => out.problems.push(format!("GitHub: {e}")),
        }
    }
    if !plan.only.is_empty() {
        work.retain(|w| {
            let short = w.full.rsplit('/').next().unwrap_or(&w.full);
            plan.only.iter().any(|o| o.eq_ignore_ascii_case(&w.full) || o.eq_ignore_ascii_case(short))
        });
    }
    if work.is_empty() {
        return Err(if out.problems.is_empty() {
            "nothing to back up".into()
        } else {
            out.problems.join("; ")
        });
    }

    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    // What a stopped or failed run left.
    for e in fs::read_dir(dest).map_err(|e| format!("{}: {e}", dest.display()))?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.strip_suffix(PARTIAL).is_some_and(is_set_name) {
            let _ = remove_tree(&e.path());
        }
    }
    let previous = previous_backups(dest);

    // ---- what changed since the last backup
    let total = work.len();
    let no_refs = text_hash(Vec::new());
    for (i, w) in work.iter_mut().enumerate() {
        log.say(format!("checking {} for changes ({} of {total})", w.full, i + 1));
        w.fp = match &w.what {
            What::Scripts(files) => server_files_fingerprint(files),
            What::Loose(files) => Some(loose_fingerprint(files)),
            What::Repo(r) if r.origin == Origin::Server => r.git_dir.as_deref().map(repo_fingerprint),
            What::Repo(r) => github_fingerprint(&r.full_name),
        };
        if matches!(w.what, What::Repo(_)) && w.fp.as_deref() == Some(no_refs.as_str()) {
            w.empty = true;
            w.changed = false;
            log.say(format!("{:<14} {:<40} empty repository, nothing to back up", w.source, w.full));
            continue;
        }
        let mut prev = previous.get(&format!("{}|{}", w.source, w.full)).cloned();
        // A repo moved from GitHub to the git server keeps its history, so
        // its last GitHub copy counts if nothing was pushed since.
        let mut moved = None;
        if prev.is_none()
            && w.source == FROM_SERVER
            && let What::Repo(r) = &w.what
        {
            moved = previous
                .iter()
                .filter(|(k, _)| {
                    k.strip_prefix("github|")
                        .and_then(|full| full.rsplit_once('/'))
                        .is_some_and(|(_, n)| n.eq_ignore_ascii_case(&r.name))
                })
                .map(|(_, v)| v.clone())
                .next();
            if let Some(m) = &moved
                && w.fp.as_ref() == Some(&m.refs_hash)
            {
                prev = Some(m.clone());
            }
        }
        let state = match (&w.fp, &prev) {
            (None, _) => "could not check, backing up".to_string(),
            (Some(_), Some(p)) if moved.as_ref() == Some(p) => {
                format!("unchanged (its copy is its GitHub backup in {})", p.backup_folder)
            }
            (Some(_), None) if moved.is_some() => format!(
                "changed since its GitHub backup in {}",
                moved.as_ref().map(|m| m.backup_folder.as_str()).unwrap_or("")
            ),
            (Some(_), None) => "new, never backed up".into(),
            (Some(fp), Some(p)) if &p.refs_hash != fp => format!("changed since {}", p.backup_folder),
            _ => "unchanged".into(),
        };
        w.changed = plan.force || !state.starts_with("unchanged");
        w.prev = prev;
        log.say(format!("{:<14} {:<40} {state}", w.source, w.full));
    }

    let todo = work.iter().filter(|w| w.changed).count();
    let mut unchanged_rows: Vec<Row> = work
        .iter()
        .filter(|w| w.empty)
        .map(|w| Row {
            source: w.source.into(),
            repo: w.full.clone(),
            status: "SKIPPED".into(),
            notes: "Empty repository (no commits)".into(),
            ..Default::default()
        })
        .collect();
    unchanged_rows.extend(work.iter().filter(|w| !w.changed && !w.empty).filter_map(|w| {
            let p = w.prev.as_ref()?;
            Some(Row {
                source: w.source.into(),
                repo: w.full.clone(),
                branch: p.branch.clone(),
                commit: p.commit.clone(),
                commit_date: p.commit_date.clone(),
                files: p.files,
                refs: p.refs,
                status: "UNCHANGED".into(),
                backup_folder: p.backup_folder.clone(),
                refs_hash: w.fp.clone().unwrap_or_default(),
                notes: format!("Unchanged; latest copy is in {}", p.backup_folder),
            })
    }));
    if todo == 0 {
        log.say("nothing has changed since the last backup");
        out.rows = unchanged_rows;
        return Ok(out);
    }
    let estimate: u64 = work.iter().filter(|w| w.changed).map(|w| w.bytes).sum();
    log.say(format!("{todo} to copy, about {}", fmt_size(estimate)));

    // ---- copy
    let started = now();
    let mut name = stamp(started);
    while dest.join(&name).exists() {
        name = stamp(now() + 1);
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let build = dest.join(format!("{name}{PARTIAL}"));
    fs::create_dir_all(&build).map_err(|e| format!("{}: {e}", build.display()))?;
    let mirrors = std::env::temp_dir().join(format!("btu-git-{name}-{}", std::process::id()));
    let mut rows = unchanged_rows;
    let mut reports: Vec<size::Report> = Vec::new();

    for w in work.iter().filter(|w| w.changed) {
        let mut row = Row {
            source: w.source.into(),
            repo: w.full.clone(),
            status: "OK".into(),
            refs_hash: w.fp.clone().unwrap_or_default(),
            ..Default::default()
        };
        match &w.what {
            What::Scripts(files) => {
                let dir = build.join(FROM_SERVER);
                let zip = dir.join(format!("{SCRIPTS}.zip"));
                let named: Vec<(String, PathBuf)> = files
                    .iter()
                    .map(|f| (f.file_name().unwrap_or_default().to_string_lossy().into_owned(), f.clone()))
                    .collect();
                match fs::create_dir_all(&dir).and_then(|()| zip::write_stored(&zip, &named)) {
                    Ok(()) => {
                        row.files = files.len() as u64;
                        log.say(format!("{SCRIPTS}.zip: {} files from the git server folder", files.len()));
                    }
                    Err(e) => fail(&mut row, &mut log, format!("could not write {}: {e}", zip.display())),
                }
            }
            What::Loose(files) => {
                let dir = build.join(LOOSE_DIR);
                let mut errors = Vec::new();
                for (i, f) in files.iter().enumerate() {
                    if i % 50 == 0 {
                        log.say(format!("{LOOSE_DIR}: {} of {}  {}", i + 1, files.len(), f.rel));
                    }
                    let to = dir.join(&f.rel);
                    let r = to.parent().map_or(Ok(()), fs::create_dir_all).and_then(|()| fs::copy(&f.path, &to));
                    if let Err(e) = r {
                        errors.push(format!("{}: {e}", f.rel));
                    }
                }
                row.files = (files.len() - errors.len()) as u64;
                if errors.is_empty() {
                    log.say(format!("{LOOSE_DIR}: {} files, {}", files.len(), fmt_size(w.bytes)));
                } else {
                    fail(&mut row, &mut log, format!("{} files not copied: {}", errors.len(), errors.join("; ")));
                }
            }
            What::Repo(r) if r.origin == Origin::Server => {
                let git_dir = r.git_dir.clone().unwrap_or_default();
                let outdir = build.join(FROM_SERVER).join(&r.name);
                if let Some(h) = backup_repo(&mut row, &r.name, &git_dir, &outdir, &mut log) {
                    row.backup_folder = name.clone();
                    reports.push(size::report(&r.full_name, &git_dir, &h.branch, 10));
                }
            }
            What::Repo(r) => {
                let git_dir = mirrors.join(format!("{}.git", r.name));
                log.say(format!("downloading {} (about {})", r.full_name, fmt_size(r.bytes)));
                let _ = fs::create_dir_all(&mirrors);
                let path = git_dir.to_string_lossy().into_owned();
                let c = cmd::run("gh", &["repo", "clone", &r.full_name, &path, "--", "--mirror", "--quiet"]);
                if !c.ok {
                    fail(&mut row, &mut log, format!("download failed: {}", c.message()));
                } else {
                    fetch_lfs(&git_dir, &r.full_name, &mut log);
                    // The downloaded copy's own fingerprint, in case a push
                    // landed since the check.
                    row.refs_hash = repo_fingerprint(&git_dir);
                    let outdir = build.join(FROM_GITHUB).join(&r.name);
                    if let Some(h) = backup_repo(&mut row, &r.name, &git_dir, &outdir, &mut log) {
                        reports.push(size::report(&r.full_name, &git_dir, &h.branch, 10));
                    }
                }
                let _ = remove_tree(&git_dir);
            }
        }
        if matches!(row.status.as_str(), "OK" | "WARN") {
            row.backup_folder = name.clone();
        }
        rows.push(row);
    }
    let _ = remove_tree(&mirrors);
    rows.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.repo.to_lowercase().cmp(&b.repo.to_lowercase())));

    // ---- the folder's own files
    let write = |file: &str, text: String| fs::write(build.join(file), text).map_err(|e| format!("{file}: {e}"));
    manifest::write(&build.join("manifest.csv"), &rows).map_err(|e| format!("manifest.csv: {e}"))?;
    let mut rep = vec![format!("Where the space goes - backup {name}"), String::new()];
    for r in &reports {
        rep.extend(size::lines(r));
    }
    write("size-report.txt", rep.join("\r\n"))?;
    write("README-RESTORE.txt", restore_readme(&name))?;

    log.say("hashing every file");
    let sums = write_sums(&build)?;
    log.say(format!("checking the copy: re-reading {} files", sums));
    if let Err(problems) = check_set(&build, true, &mut |s| (log.progress)(s)) {
        out.problems.push(format!("the copy failed its check: {problems}"));
    }
    let target = dest.join(&name);
    fs::rename(&build, &target).map_err(|e| format!("could not rename {} to {name}: {e}", build.display()))?;
    out.bytes = tree_bytes(&target);
    out.folder = Some(target.clone());
    out.rows = rows;
    log.say(out.summary());
    let _ = fs::write(target.join(LOG), log.lines.join("\r\n"));
    Ok(out)
}

fn fail(row: &mut Row, log: &mut Log, why: String) {
    log.say(format!("FAILED {}: {why}", row.repo));
    row.status = "FAILED".into();
    row.notes = why;
}

/// A mirror clone brings no Git LFS files; fetched in one batch here
/// rather than one at a time by `git archive`.
fn fetch_lfs(git_dir: &Path, full: &str, log: &mut Log) {
    let Some(h) = head(git_dir) else { return };
    let r = format!("refs/heads/{}", h.branch);
    let ls = cmd::git(git_dir, &["lfs", "ls-files", "-n", &r]);
    if !ls.ok || ls.lines().next().is_none() {
        return;
    }
    log.say(format!("{full}: fetching Git LFS files"));
    let dir = format!("--git-dir={}", git_dir.display());
    let mut args: Vec<&str> = vec!["-c", "safe.directory=*"];
    args.extend_from_slice(&cmd::GH_CREDENTIALS);
    args.extend_from_slice(&[dir.as_str(), "lfs", "fetch", "origin", &r]);
    let f = cmd::run("git", &args);
    if !f.ok {
        log.say(format!("{full}: LFS fetch failed, the zip will fetch files one by one: {}", f.message()));
    }
}

/// Write the repo's zip and history bundle into `outdir` and check them.
/// Fills in `row`; returns the head it copied when it worked.
fn backup_repo(row: &mut Row, name: &str, git_dir: &Path, outdir: &Path, log: &mut Log) -> Option<Head> {
    let Some(h) = head(git_dir) else {
        row.status = "SKIPPED".into();
        row.notes = "Empty repository (no commits)".into();
        log.say(format!("{}: empty repository, nothing to back up", row.repo));
        return None;
    };
    row.branch = h.branch.clone();
    row.commit = h.sha.clone();
    row.commit_date = h.date.clone();
    if let Err(e) = fs::create_dir_all(outdir) {
        fail(row, log, format!("{}: {e}", outdir.display()));
        return None;
    }
    let reference = format!("refs/heads/{}", h.branch);

    // 1. The latest commit's files.
    log.say(format!("{}: snapshot zip of {}@{}", row.repo, h.branch, h.short));
    let safe: String = h.branch.chars().map(|c| if r#"\/:*?"<>|"#.contains(c) { '-' } else { c }).collect();
    let zip_path = outdir.join(format!("{name}_{safe}_{}.zip", h.short));
    let zp = zip_path.to_string_lossy().into_owned();
    let prefix = format!("--prefix={name}/");
    let a = cmd::git(git_dir, &["archive", "--format=zip", &prefix, "-o", &zp, &reference]);
    if !a.ok {
        fail(row, log, format!("git archive failed: {}", a.message()));
        return None;
    }
    let expected = cmd::git(git_dir, &["ls-tree", "-r", &reference])
        .lines()
        .filter(|l| l.split_whitespace().nth(1) == Some("blob"))
        .count();
    match zip::count_files(&zip_path) {
        Ok(n) => {
            row.files = n as u64;
            if n != expected {
                row.status = "WARN".into();
                row.notes = format!("Zip has {n} files, commit has {expected} (export-ignore in .gitattributes?)");
                log.say(format!("{}: zip has {n} files, commit has {expected}", row.repo));
            }
        }
        Err(e) => {
            fail(row, log, format!("the zip can't be read back: {e}"));
            return None;
        }
    }

    // 2. Every branch and tag, restorable with `git clone`.
    log.say(format!("{}: history bundle", row.repo));
    let bundle = outdir.join(format!("{name}_full-history.bundle"));
    let bp = bundle.to_string_lossy().into_owned();
    let b = cmd::git(git_dir, &["bundle", "create", &bp, "--branches", "--tags"]);
    if !b.ok {
        fail(row, log, format!("git bundle failed: {}", b.message()));
        return None;
    }
    let v = cmd::git(git_dir, &["bundle", "verify", "--quiet", &bp]);
    let heads = cmd::git(git_dir, &["bundle", "list-heads", &bp])
        .lines()
        .filter(|l| l.len() > 41 && l.as_bytes()[..40].iter().all(u8::is_ascii_hexdigit) && l[40..].starts_with(" refs/"))
        .count();
    row.refs = heads as u64;
    if !v.ok {
        fail(row, log, format!("the bundle failed its check: {}", v.message()));
        return None;
    }
    if heads != h.refs {
        fail(row, log, format!("the bundle has {heads} refs, the repo has {}", h.refs));
        return None;
    }
    if row.status == "OK" {
        let size = |p: &Path| fs::metadata(p).map_or(0, |m| m.len());
        log.say(format!(
            "{}  {}@{}  {} files, {heads} refs  ({} + {})",
            row.repo,
            h.branch,
            h.short,
            row.files,
            fmt_size(size(&zip_path)),
            fmt_size(size(&bundle))
        ));
    }
    Some(h)
}

fn restore_readme(name: &str) -> String {
    format!(
        "Git repository backup - {name}\r\n\
Made by BTU\r\n\
\r\n\
Each repo folder holds:\r\n\
  <repo>_<branch>_<commit>.zip    Source files of the latest commit on the default branch.\r\n\
                                  Just unzip it.\r\n\
  <repo>_full-history.bundle      Every branch, tag and commit. Restore a working repo with:\r\n\
                                      git clone <repo>_full-history.bundle <repo>\r\n\
                                  then point it back at a server with:\r\n\
                                      git remote set-url origin <url>\r\n\
\r\n\
local-server\\_server-scripts.zip holds the git server folder's own files\r\n\
(scripts and notes next to the repos). loose-backups\\ (if present) is a\r\n\
straight copy of the git server's loose-backups folder.\r\n\
\r\n\
Only what changed since the previous backup is in this folder. For the rest,\r\n\
manifest.csv says UNCHANGED and its BackupFolder column names the earlier\r\n\
backup folder that holds the latest copy.\r\n\
\r\n\
manifest.csv     every repo, its commit, its result, and which folder holds its copy\r\n\
size-report.txt  largest files and folders in each repo, and in its history\r\n\
SHA256SUMS.txt   SHA-256 of every file; re-check with: btu git verify <this folder>\r\n"
    )
}

// ------------------------------------------------------------------ hashes and checks

/// Every file under `root` but the sums and the log, relative, `/`-separated, sorted.
fn listed_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(p);
                continue;
            }
            let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            if rel == SUMS || rel == LOG {
                continue;
            }
            out.push((rel, p));
        }
    }
    out.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    out
}

/// Write `SHA256SUMS.txt` for the folder; returns how many files it lists.
fn write_sums(root: &Path) -> Result<usize, String> {
    let files = listed_files(root);
    let mut text = String::new();
    for (rel, p) in &files {
        let (h, _) = sha::of_file(p).map_err(|e| format!("{rel}: {e}"))?;
        text.push_str(&format!("{h}  {rel}\r\n"));
    }
    fs::write(root.join(SUMS), text).map_err(|e| format!("{SUMS}: {e}"))?;
    Ok(files.len())
}

/// Check one backup folder against its `SHA256SUMS.txt`: every file is
/// there with the right size (`full`: re-read and re-hashed). The words
/// to keep, or what is wrong.
pub fn check_set(set: &Path, full: bool, progress: &mut dyn FnMut(&str)) -> Result<String, String> {
    let text = fs::read_to_string(set.join(SUMS)).map_err(|e| format!("{}: {e}", set.join(SUMS).display()))?;
    let entries: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| {
            let l = l.trim_end_matches('\r');
            (l.len() > 66 && l.as_bytes()[..64].iter().all(u8::is_ascii_hexdigit) && &l[64..66] == "  ")
                .then(|| (&l[..64], &l[66..]))
        })
        .collect();
    let mut bad = Vec::new();
    let mut bytes = 0u64;
    for (i, (hash, rel)) in entries.iter().enumerate() {
        let p = set.join(rel.replace('/', "\\"));
        if full {
            progress(&format!("{} of {} files: {rel}", i + 1, entries.len()));
            match sha::of_file(&p) {
                Ok((h, n)) => {
                    bytes += n;
                    if !h.eq_ignore_ascii_case(hash) {
                        bad.push(format!("hash mismatch: {rel}"));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => bad.push(format!("missing: {rel}")),
                Err(e) => bad.push(format!("{rel}: {e}")),
            }
        } else {
            match fs::metadata(&p) {
                Ok(m) => bytes += m.len(),
                Err(_) => bad.push(format!("missing: {rel}")),
            }
        }
    }
    if bad.is_empty() {
        Ok(format!(
            "{} files{}, {}",
            entries.len(),
            if full { " match their SHA-256 hashes" } else { " there" },
            fmt_size(bytes)
        ))
    } else {
        Err(format!(
            "{} of {} files: {}{}",
            bad.len(),
            entries.len(),
            bad.iter().take(5).cloned().collect::<Vec<_>>().join("; "),
            if bad.len() > 5 { "; ..." } else { "" }
        ))
    }
}

/// One finished backup folder.
#[derive(Debug, Clone)]
pub struct SetInfo {
    pub name: String,
    pub path: PathBuf,
    /// Unix seconds, when the run started (from the name).
    pub time: u64,
    /// Repos copied into it, and repos it lists as unchanged.
    pub copied: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub files: usize,
    pub bytes: u64,
}

/// Every finished backup folder in `dest`, oldest first.
pub fn sets(dest: &Path) -> Vec<SetInfo> {
    let mut v: Vec<SetInfo> = sets_newest_first(dest)
        .into_iter()
        .map(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let rows = manifest::read(&path.join("manifest.csv")).unwrap_or_default();
            let n = |s: &[&str]| rows.iter().filter(|r| s.contains(&r.status.as_str())).count();
            let files = listed_files(&path);
            SetInfo {
                time: set_time(&name, &path),
                copied: n(&["OK", "WARN"]),
                unchanged: n(&["UNCHANGED"]),
                failed: n(&["FAILED"]),
                bytes: files.iter().filter_map(|(_, p)| fs::metadata(p).ok()).map(|m| m.len()).sum(),
                files: files.len(),
                name,
                path,
            }
        })
        .collect();
    v.reverse();
    v
}

/// When a backup folder's run started: its name is that time, local;
/// found by stepping from the folder's own creation time.
fn set_time(name: &str, path: &Path) -> u64 {
    let created = fs::metadata(path)
        .and_then(|m| m.created())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    // The name is the local time the run started, which is a little
    // before the folder was made; look back up to two days for it.
    (0..2 * 86_400u64)
        .map(|back| created.saturating_sub(back))
        .find(|t| stamp(*t) == name)
        .unwrap_or(created)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_names() {
        assert!(is_set_name("2026-12-08_101500"));
        assert!(!is_set_name("2026-12-08_101500.partial"));
        assert!(!is_set_name("2026-12-08 101500"));
        assert!(!is_set_name("notes"));
        assert_eq!(stamp(now()).len(), 17);
        assert!(is_set_name(&stamp(now())));
    }

    #[test]
    fn sizes() {
        assert_eq!(fmt_size(10), "10 B");
        assert_eq!(fmt_size(2048), "2 KB");
        assert_eq!(fmt_size(3 * 1024 * 1024 / 2), "1.5 MB");
    }

    #[test]
    fn fingerprint_ignores_order_and_blanks() {
        let a = text_hash(vec!["b".to_string(), String::new(), "a".to_string()]);
        let b = text_hash(vec!["a".to_string(), "b".to_string()]);
        assert_eq!(a, b);
        assert_eq!(b, sha::of_bytes(b"a\nb"));
    }
}

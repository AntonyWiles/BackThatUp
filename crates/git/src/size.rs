//! Where a repository's space goes: the largest files and folders in its
//! latest commit, and the files taking the most space across its history
//! (old versions and deleted files are why a history bundle can be far
//! bigger than the snapshot zip).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::cmd;

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub path: String,
    pub bytes: u64,
    pub versions: u64,
    /// No longer in the latest commit.
    pub deleted: bool,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub name: String,
    pub branch: String,
    pub file_count: usize,
    pub current_bytes: u64,
    pub history_bytes: u64,
    pub files: Vec<Entry>,
    pub folders: Vec<Entry>,
    pub history: Vec<HistoryEntry>,
}

/// The report for `branch` (its short name) of the bare repo `git_dir`,
/// `top` of each list.
pub fn report(name: &str, git_dir: &Path, branch: &str, top: usize) -> Report {
    let reference = format!("refs/heads/{branch}");
    let mut files = Vec::new();
    let mut folders: HashMap<String, u64> = HashMap::new();
    let mut current: HashSet<String> = HashSet::new();
    for line in cmd::git(git_dir, &["ls-tree", "-r", "-l", &reference]).lines() {
        // "<mode> blob <sha> <size>\t<path>"
        let Some((meta, path)) = line.split_once('\t') else { continue };
        let m: Vec<&str> = meta.split_whitespace().collect();
        if m.len() != 4 || m[1] != "blob" {
            continue;
        }
        let Ok(size) = m[3].parse::<u64>() else { continue };
        files.push(Entry { path: path.to_string(), bytes: size });
        current.insert(path.to_string());
        let parts: Vec<&str> = path.split('/').collect();
        for i in 1..parts.len() {
            *folders.entry(format!("{}/", parts[..i].join("/"))).or_default() += size;
        }
    }

    // Every version of every file in branch and tag history, per path.
    // Objects only reachable from other refs (GitHub's pull-request refs)
    // are not in the bundle, so rev-list leaves them out.
    let mut blob_size: HashMap<String, u64> = HashMap::new();
    let check = cmd::git(
        git_dir,
        &["cat-file", "--batch-all-objects", "--batch-check=%(objecttype) %(objectname) %(objectsize)"],
    );
    for line in check.lines() {
        let mut it = line.split(' ');
        if it.next() != Some("blob") {
            continue;
        }
        if let (Some(sha), Some(sz)) = (it.next(), it.next().and_then(|s| s.parse().ok())) {
            blob_size.insert(sha.to_string(), sz);
        }
    }
    let mut by_path: HashMap<String, (u64, u64)> = HashMap::new();
    let mut history_bytes = 0;
    for line in cmd::git(git_dir, &["rev-list", "--objects", "--branches", "--tags"]).lines() {
        if line.len() <= 41 {
            continue;
        }
        let (sha, path) = (&line[..40], &line[41..]);
        let Some(&sz) = blob_size.get(sha) else { continue };
        let e = by_path.entry(path.to_string()).or_default();
        e.0 += sz;
        e.1 += 1;
        history_bytes += sz;
    }
    let mut history: Vec<HistoryEntry> = by_path
        .into_iter()
        .map(|(path, (bytes, versions))| HistoryEntry {
            deleted: !current.contains(&path),
            path,
            bytes,
            versions,
        })
        .collect();
    history.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    history.truncate(top);

    let current_bytes = files.iter().map(|f| f.bytes).sum();
    let file_count = files.len();
    files.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    files.truncate(top);
    let mut folders: Vec<Entry> = folders.into_iter().map(|(path, bytes)| Entry { path, bytes }).collect();
    folders.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    folders.truncate(top);
    Report {
        name: name.to_string(),
        branch: branch.to_string(),
        file_count,
        current_bytes,
        history_bytes,
        files,
        folders,
        history,
    }
}

fn row(bytes: u64, text: &str) -> String {
    format!("      {:>10}  {text}", crate::fmt_size(bytes))
}

/// The report as text lines, as in `size-report.txt`.
pub fn lines(r: &Report) -> Vec<String> {
    let mut out = vec![format!(
        "  {}  ({}: {} files, {}; all history {}, uncompressed)",
        r.name,
        r.branch,
        r.file_count,
        crate::fmt_size(r.current_bytes),
        crate::fmt_size(r.history_bytes)
    )];
    out.push("    Largest folders (latest commit)".into());
    if r.folders.is_empty() {
        out.push("      (all files are at the top level)".into());
    }
    out.extend(r.folders.iter().map(|e| row(e.bytes, &e.path)));
    out.push("    Largest files (latest commit)".into());
    out.extend(r.files.iter().map(|e| row(e.bytes, &e.path)));
    out.push("    Most space in history (all versions of a file added together)".into());
    out.extend(r.history.iter().map(|h| {
        row(
            h.bytes,
            &format!(
                "{}  ({} version{}){}",
                h.path,
                h.versions,
                if h.versions == 1 { "" } else { "s" },
                if h.deleted { "   <- deleted" } else { "" }
            ),
        )
    }));
    out.push(String::new());
    out
}

/// The largest files across many repos' latest commits.
pub fn top_files(reports: &[Report], top: usize) -> Vec<(u64, String)> {
    let mut all: Vec<(u64, String)> = reports
        .iter()
        .flat_map(|r| r.files.iter().map(move |f| (f.bytes, format!("{}: {}", r.name, f.path))))
        .collect();
    all.sort_by(|a, b| b.0.cmp(&a.0));
    all.truncate(top);
    all
}

/// The files taking the most space in history across many repos.
pub fn top_history(reports: &[Report], top: usize) -> Vec<(u64, String)> {
    let mut all: Vec<(u64, String)> = reports
        .iter()
        .flat_map(|r| {
            r.history.iter().map(move |h| {
                (
                    h.bytes,
                    format!(
                        "{}: {}  ({}x){}",
                        r.name,
                        h.path,
                        h.versions,
                        if h.deleted { "   <- deleted" } else { "" }
                    ),
                )
            })
        })
        .collect();
    all.sort_by(|a, b| b.0.cmp(&a.0));
    all.truncate(top);
    all
}

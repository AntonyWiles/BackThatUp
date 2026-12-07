//! What was opened and changed in the file views: `history.jsonl` next to
//! the settings, one entry per line, oldest first.
//!
//! New entries are appended. An opened folder or file seen again the same
//! day moves to the newest place instead of being listed twice; the file
//! keeps both lines until it is next rewritten (when it is loaded with more
//! lines than entries, or entries are removed).

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use btu_jobs::Store;
use serde::{Deserialize, Serialize};

/// The longest history is kept: three months.
pub const MAX_DAYS: u32 = 90;
/// No more entries than this, however many days are kept.
pub const MAX_ENTRIES: usize = 100_000;

/// What happened.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A folder was shown.
    Folder,
    /// A file was opened.
    File,
    Copied,
    Moved,
    Renamed,
    /// Sent to the Recycle Bin.
    Recycled,
    /// Deleted for good.
    Deleted,
    /// A new folder was made.
    Created,
}

impl Kind {
    /// An opening, not a change to the files.
    pub fn is_open(self) -> bool {
        matches!(self, Kind::Folder | Kind::File)
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Folder | Kind::File => "Opened",
            Kind::Copied => "Copied",
            Kind::Moved => "Moved",
            Kind::Renamed => "Renamed",
            Kind::Recycled => "Recycled",
            Kind::Deleted => "Deleted",
            Kind::Created => "Created",
        }
    }
}

/// One thing that happened.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// When, in Unix seconds.
    pub t: u64,
    pub kind: Kind,
    /// What was opened or changed (for a copy, move or rename: where it was).
    pub path: String,
    /// Where it went (copy, move, rename).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Whether it was a folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dir: bool,
    /// Tells entries apart while the window is open; not saved.
    #[serde(skip)]
    pub id: u64,
}

impl Entry {
    pub fn new(t: u64, kind: Kind, path: impl Into<String>, to: Option<String>, dir: bool) -> Entry {
        Entry { t, kind, path: path.into(), to, dir: dir || kind == Kind::Folder, id: 0 }
    }

    /// Where the thing is now (after a copy, move or rename, its new place).
    pub fn target(&self) -> &str {
        self.to.as_deref().unwrap_or(&self.path)
    }

    /// Whether it should still be there (not deleted).
    pub fn kept(&self) -> bool {
        !matches!(self.kind, Kind::Recycled | Kind::Deleted)
    }
}

/// Which kinds of entries are recorded, and for how long.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(default)]
pub struct Prefs {
    /// Record anything at all.
    pub on: bool,
    /// Days entries are kept, up to [`MAX_DAYS`].
    pub days: u32,
    pub folders: bool,
    pub files: bool,
    /// Copies, moves, renames, deletes and new folders.
    pub changes: bool,
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs { on: true, days: MAX_DAYS, folders: true, files: true, changes: true }
    }
}

impl Prefs {
    /// Whether `kind` is recorded.
    pub fn records(&self, kind: Kind) -> bool {
        self.on
            && match kind {
                Kind::Folder => self.folders,
                Kind::File => self.files,
                _ => self.changes,
            }
    }

    /// Days kept, within 1..=[`MAX_DAYS`].
    pub fn days(&self) -> u32 {
        self.days.clamp(1, MAX_DAYS)
    }
}

/// The history, oldest first.
pub struct History {
    file: Option<PathBuf>,
    entries: Vec<Entry>,
    next_id: u64,
    /// Bumped on every change, so views know to look again.
    pub generation: u64,
}

/// The day `t` falls on, in local time.
fn day(t: u64) -> i64 {
    btu_core::time::Local::of(t).map_or((t / 86_400) as i64, |l| l.days())
}

pub fn path(store: &Store) -> PathBuf {
    store.dir().join("history.jsonl")
}

impl History {
    /// A history that is not saved (the recovery window).
    pub fn none() -> History {
        History { file: None, entries: Vec::new(), next_id: 1, generation: 0 }
    }

    /// Read `file`, dropping what is older than `days` (and lines it can't
    /// read). The file is written again when that made it smaller.
    pub fn load(file: &Path, days: u32, now: u64) -> History {
        let mut h = History { file: Some(file.to_path_buf()), ..History::none() };
        let text = fs::read_to_string(file).unwrap_or_default();
        let mut lines = 0;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            lines += 1;
            if let Ok(e) = serde_json::from_str::<Entry>(line) {
                h.insert(e);
            }
        }
        h.cut(days, now);
        if lines != h.entries.len() {
            let _ = h.rewrite();
        }
        h
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Add `e` in memory, keeping each folder or file opened once a day.
    fn insert(&mut self, mut e: Entry) {
        if e.kind.is_open() {
            let d = day(e.t);
            let same = self
                .entries
                .iter()
                .rev()
                .take_while(|x| day(x.t) == d)
                .position(|x| x.kind == e.kind && x.path.eq_ignore_ascii_case(&e.path));
            if let Some(back) = same {
                let i = self.entries.len() - 1 - back;
                self.entries.remove(i);
            }
        }
        e.id = self.next_id;
        self.next_id += 1;
        self.entries.push(e);
        if self.entries.len() > MAX_ENTRIES {
            let extra = self.entries.len() - MAX_ENTRIES;
            self.entries.drain(..extra);
        }
        self.generation += 1;
    }

    /// Record `e` and add it to the file.
    pub fn add(&mut self, e: Entry) -> Result<(), String> {
        let line = serde_json::to_string(&e).expect("serializes");
        self.insert(e);
        let Some(file) = &self.file else { return Ok(()) };
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let mut f = fs::OpenOptions::new().create(true).append(true).open(file).map_err(|e| format!("{}: {e}", file.display()))?;
        writeln!(f, "{line}").map_err(|e| format!("{}: {e}", file.display()))
    }

    /// Drop entries older than `days` (in memory only). True if any went.
    fn cut(&mut self, days: u32, now: u64) -> bool {
        let oldest = now.saturating_sub(days.clamp(1, MAX_DAYS) as u64 * 86_400);
        let before = self.entries.len();
        self.entries.retain(|e| e.t >= oldest);
        let gone = self.entries.len() != before;
        if gone {
            self.generation += 1;
        }
        gone
    }

    /// Drop entries older than `days`, and save.
    pub fn prune(&mut self, days: u32, now: u64) -> Result<usize, String> {
        let before = self.entries.len();
        if self.cut(days, now) {
            self.rewrite()?;
        }
        Ok(before - self.entries.len())
    }

    /// Forget the entries with these ids.
    pub fn remove(&mut self, ids: &HashSet<u64>) -> Result<usize, String> {
        let before = self.entries.len();
        self.entries.retain(|e| !ids.contains(&e.id));
        let gone = before - self.entries.len();
        if gone > 0 {
            self.generation += 1;
            self.rewrite()?;
        }
        Ok(gone)
    }

    /// Forget the entries from `since` on (the last hour, today...).
    pub fn remove_since(&mut self, since: u64) -> Result<usize, String> {
        let ids: HashSet<u64> = self.entries.iter().filter(|e| e.t >= since).map(|e| e.id).collect();
        self.remove(&ids)
    }

    /// Forget everything.
    pub fn clear(&mut self) -> Result<(), String> {
        self.entries.clear();
        self.generation += 1;
        match &self.file {
            Some(f) if f.exists() => fs::remove_file(f).map_err(|e| format!("{}: {e}", f.display())),
            _ => Ok(()),
        }
    }

    /// Size of the file on disk.
    pub fn file_size(&self) -> u64 {
        self.file.as_ref().and_then(|f| fs::metadata(f).ok()).map_or(0, |m| m.len())
    }

    fn rewrite(&self) -> Result<(), String> {
        let Some(file) = &self.file else { return Ok(()) };
        if self.entries.is_empty() {
            return match fs::remove_file(file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", file.display())),
                _ => Ok(()),
            };
        }
        let mut text = String::new();
        for e in &self.entries {
            text.push_str(&serde_json::to_string(e).expect("serializes"));
            text.push('\n');
        }
        let tmp = file.with_extension("tmp");
        fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, file).map_err(|e| format!("{}: {e}", file.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("btu-history-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("history.jsonl")
    }

    // Noon, 2026-12-01 UTC: far from midnight in any time zone.
    const T: u64 = 1_796_126_400;

    #[test]
    fn same_folder_twice_a_day_is_one_entry() {
        let f = file("twice");
        let mut h = History::load(&f, MAX_DAYS, T);
        h.add(Entry::new(T, Kind::Folder, r"C:\A", None, true)).unwrap();
        h.add(Entry::new(T + 60, Kind::File, r"C:\A\x.txt", None, false)).unwrap();
        h.add(Entry::new(T + 120, Kind::Folder, r"c:\a", None, true)).unwrap();
        let paths: Vec<_> = h.entries().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, [r"C:\A\x.txt", r"c:\a"]);
        // The file had three lines; read back it is two, and rewritten so.
        let h = History::load(&f, MAX_DAYS, T + 200);
        assert_eq!(h.entries().len(), 2);
        assert_eq!(fs::read_to_string(&f).unwrap().lines().count(), 2);
        // Another day: listed again.
        let mut h = h;
        h.add(Entry::new(T + 86_400, Kind::Folder, r"C:\A", None, true)).unwrap();
        assert_eq!(h.entries().len(), 3);
        let _ = fs::remove_dir_all(f.parent().unwrap());
    }

    #[test]
    fn changes_are_never_merged() {
        let mut h = History::none();
        for _ in 0..2 {
            h.add(Entry::new(T, Kind::Copied, r"C:\a.txt", Some(r"D:\a.txt".into()), false)).unwrap();
        }
        assert_eq!(h.entries().len(), 2);
        assert_eq!(h.entries()[0].target(), r"D:\a.txt");
    }

    #[test]
    fn old_entries_go_and_removal_is_saved() {
        let f = file("old");
        let mut h = History::load(&f, MAX_DAYS, T);
        h.add(Entry::new(T - 100 * 86_400, Kind::File, r"C:\old.txt", None, false)).unwrap();
        h.add(Entry::new(T - 10 * 86_400, Kind::File, r"C:\mid.txt", None, false)).unwrap();
        h.add(Entry::new(T, Kind::Deleted, r"C:\new.txt", None, false)).unwrap();
        let mut h = History::load(&f, MAX_DAYS, T);
        assert_eq!(h.entries().len(), 2, "past three months is dropped");
        assert_eq!(h.prune(7, T).unwrap(), 1);
        assert_eq!(History::load(&f, MAX_DAYS, T).entries().len(), 1);
        h.add(Entry::new(T + 5, Kind::Folder, r"C:\X", None, true)).unwrap();
        let id = h.entries()[1].id;
        assert_eq!(h.remove(&HashSet::from([id])).unwrap(), 1);
        let back = History::load(&f, MAX_DAYS, T + 10);
        assert_eq!(back.entries().iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), [r"C:\new.txt"]);
        h.clear().unwrap();
        assert!(!f.exists());
        assert!(History::load(&f, MAX_DAYS, T).entries().is_empty());
        let _ = fs::remove_dir_all(f.parent().unwrap());
    }

    #[test]
    fn days_kept_are_capped_at_three_months() {
        let p = Prefs { days: 400, ..Prefs::default() };
        assert_eq!(p.days(), MAX_DAYS);
        assert_eq!(Prefs { days: 0, ..p }.days(), 1);
        let off = Prefs { changes: false, ..Prefs::default() };
        assert!(off.records(Kind::Folder) && !off.records(Kind::Moved));
        assert!(!Prefs { on: false, ..Prefs::default() }.records(Kind::File));
    }

    #[test]
    fn bad_lines_are_skipped() {
        let f = file("bad");
        fs::write(&f, "not json\n{\"t\":1796126400,\"kind\":\"file\",\"path\":\"C:\\\\a.txt\"}\n").unwrap();
        let h = History::load(&f, MAX_DAYS, T);
        assert_eq!(h.entries().len(), 1);
        assert_eq!(h.entries()[0].path, r"C:\a.txt");
        let _ = fs::remove_dir_all(f.parent().unwrap());
    }
}

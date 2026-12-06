//! Backup commander: every drive, folder and file in an Explorer-style
//! window, with what all the jobs together do with each of them.
//!
//! - Left: drives and folders as a tree, each with a status dot.
//! - Middle: the open folder's contents with columns for the backup status,
//!   the jobs that back each item up, when that last happened and where to.
//! - Right: everything about the selected item: every job that has a say
//!   about it, how (backed up, unticked, left out by a rule...), the last
//!   good run, the last check of the backup, the next run, the destination
//!   and the backed-up copy itself.
//!
//! Right-click anything to back it up now, make a new job from it, add it
//! to a job, exclude it from one, restore it, or the usual Explorer things.
//!
//! The status comes from the job definitions (see [`btu_jobs::coverage`])
//! and the run history, so it costs nothing to show for every row on screen.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use btu_core::time;
use btu_jobs::coverage::{self, Cover, Coverage, Hit, Status};
use btu_jobs::selection::{Selection, norm, within};
use btu_jobs::{Config, Job, Kind, State};
use btu_scan::{drives, human_bytes};
use egui::{self, Color32, RichText, Sense};
use serde_json::{Value, json};

use super::details::{self, Entry};
use super::menu::{self, PathAct};
use super::style::{self, ACCENT, ACCENT_BG, AMBER, GREEN, MUTED, RED, icon};
use super::{App, Tab, backups, editor, files, job_health, now_secs, restore, sizes};

const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;

/// Which rows the list shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Show {
    All,
    /// Not backed up, excluded, or only by jobs that are off.
    NotBacked,
    /// Backed up (at least in part).
    Backed,
    /// Backed up, but something wants a look: changed since, overdue, failed.
    Attention,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Sort {
    Name,
    Size,
    Modified,
    Status,
    Last,
}

/// How a row looks: the combined state, in colour and words.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub status: Status,
    pub color: Color32,
    pub word: String,
    /// Wants a look (amber or red).
    pub attention: bool,
    /// The newest good run of a job that backs it up.
    pub last: Option<u64>,
    /// Enabled jobs that back it up (indexes into the jobs).
    pub jobs: Vec<usize>,
    /// The job whose run the look comes from, and when that run started:
    /// a folder is checked for files written since.
    pub since: Option<(usize, u64)>,
    /// A file in this folder written after that run started.
    pub changed: Option<String>,
}

pub struct Row {
    pub e: Entry,
    pub hits: Vec<Hit>,
    pub look: Look,
    /// How big it is: a file's size, a drive's used space, a folder's
    /// scanned size (None until it is scanned).
    pub bytes: Option<u64>,
}

/// Something to do, from a button, a menu or the control API.
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Navigate(Option<String>),
    /// Run every enabled job that backs any of these up.
    BackUp(Vec<String>),
    RunJob(String),
    NewJob(Vec<String>),
    AddTo(String, Vec<String>),
    Exclude(String, Vec<String>),
    Include(String, Vec<String>),
    EditJob(String),
    Restore(String),
    /// Open the job's destination on the Destinations page.
    ShowDest(String),
    OpenCopy(String),
    Path(String, PathAct),
}

/// A key press in the list (when nothing is being typed).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    /// Enter: open the folder or file under the cursor.
    Open,
    /// Backspace or Alt+Up.
    Parent,
    /// Alt+Left.
    Back,
    /// Ctrl+A.
    All,
    /// Escape.
    Clear,
    /// F5: read the folders again and look through them again.
    Refresh,
}

impl Nav {
    pub fn parse(s: &str) -> Option<Nav> {
        Some(match s.to_ascii_lowercase().as_str() {
            "up" => Nav::Up,
            "down" => Nav::Down,
            "pageup" => Nav::PageUp,
            "pagedown" => Nav::PageDown,
            "home" => Nav::Home,
            "end" => Nav::End,
            "enter" | "open" => Nav::Open,
            "backspace" | "parent" => Nav::Parent,
            "back" => Nav::Back,
            "all" => Nav::All,
            "escape" | "clear" => Nav::Clear,
            "f5" | "refresh" => Nav::Refresh,
            _ => return None,
        })
    }
}

/// A folder read from disk (`None`: the drives), and when.
type Listing = (Option<String>, Result<Vec<Entry>, String>, Instant);

pub struct View {
    /// The open folder; `None` is "This PC" (the drives).
    pub folder: Option<String>,
    back: Vec<Option<String>>,
    path_edit: String,
    path_edit_for: Option<Option<String>>,
    /// Selected rows (full paths).
    pub selected: Vec<String>,
    anchor: Option<String>,
    /// The row the keyboard moves from (the last one clicked or moved to).
    pub cursor: Option<String>,
    /// Bring this row into view on the next frame.
    scroll_to: Option<String>,
    /// The list's scroll position and how many rows fit, last frame.
    list_off: f32,
    page: usize,
    pub sort: Sort,
    pub descending: bool,
    pub show: Show,
    pub show_hidden: bool,
    pub show_dates: bool,
    pub info_pane: bool,
    pub filter: String,
    /// Tree: open folders (lowercase) and their subfolders.
    open: HashSet<String>,
    dirs: HashMap<String, Result<Vec<(String, String)>, String>>,
    drives: Vec<drives::Drive>,
    listing: Option<Listing>,
    /// The coverage of the job file it was built from.
    cov: Option<(String, Arc<Coverage>)>,
    changes: Changes,
    scroll_tree: bool,
    /// A tree folder just expanded: scroll its subfolders into view.
    tree_expand: Option<String>,
    /// The folder tree is shown under Backup commander in the side rail.
    pub rail_open: bool,
    /// Start the list at the top next frame (a different folder is open).
    list_top: bool,
    /// List column widths, by `COL_*`; a Name width of 0 fills the space left.
    col_w: [f32; 7],
    /// The column being resized and its width when the drag began.
    col_drag: Option<(usize, f32)>,
    /// The layout as last loaded or saved; `None` until loaded.
    saved: Option<Layout>,
    /// Space before the header's Name, matched to where the rows' names start.
    head_pad: f32,
    /// Whole-disk partition jobs: the drive roots their newest backup took
    /// (see [`Coverage::with_mounts`]), from the Destinations look.
    pub mounts: HashMap<String, Vec<String>>,
}

/// How the commander is laid out, saved per user between runs.
#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Layout {
    col_w: [f32; 7],
    sort: Sort,
    descending: bool,
    show: Show,
    show_hidden: bool,
    show_dates: bool,
    info_pane: bool,
    rail_open: bool,
}

impl Default for Layout {
    fn default() -> Self {
        let v = View::default();
        v.layout()
    }
}

/// Kept with the other settings, next to the job file.
fn layout_path(dir: &Path) -> std::path::PathBuf {
    dir.join("commander.json")
}

impl View {
    fn layout(&self) -> Layout {
        Layout {
            col_w: self.col_w,
            sort: self.sort,
            descending: self.descending,
            show: self.show,
            show_hidden: self.show_hidden,
            show_dates: self.show_dates,
            info_pane: self.info_pane,
            rail_open: self.rail_open,
        }
    }

    /// Load the saved layout on first use; save it when it has changed
    /// (not mid-drag).
    fn sync_layout(&mut self, ctx: &egui::Context, dir: &Path) {
        let Some(saved) = &self.saved else {
            let l: Layout = std::fs::read(layout_path(dir))
                .ok()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .unwrap_or_else(|| self.layout());
            self.col_w = l.col_w;
            for (w, d) in self.col_w.iter_mut().zip(COL_W).skip(1) {
                if !w.is_finite() || *w < 30.0 {
                    *w = d;
                }
            }
            self.sort = l.sort;
            self.descending = l.descending;
            self.show = l.show;
            self.show_hidden = l.show_hidden;
            self.show_dates = l.show_dates;
            self.info_pane = l.info_pane;
            self.rail_open = l.rail_open;
            self.saved = Some(self.layout());
            return;
        };
        let now = self.layout();
        if now == *saved || ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let p = layout_path(dir);
        let _ = std::fs::create_dir_all(dir);
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&now).expect("serializes")).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
        self.saved = Some(now);
    }
}

const COL_NAME: usize = 0;
const COL_SIZE: usize = 1;
const COL_MODIFIED: usize = 2;
const COL_STATUS: usize = 3;
const COL_JOBS: usize = 4;
const COL_LAST: usize = 5;
const COL_DEST: usize = 6;
const COL_W: [f32; 7] = [0.0, 80.0, 130.0, 290.0, 140.0, 110.0, 280.0];

impl Default for View {
    fn default() -> Self {
        View {
            folder: None,
            back: Vec::new(),
            path_edit: String::new(),
            path_edit_for: None,
            selected: Vec::new(),
            anchor: None,
            cursor: None,
            scroll_to: None,
            list_off: 0.0,
            page: 10,
            sort: Sort::Name,
            descending: false,
            show: Show::All,
            show_hidden: false,
            show_dates: false,
            info_pane: true,
            filter: String::new(),
            open: HashSet::new(),
            dirs: HashMap::new(),
            drives: Vec::new(),
            listing: None,
            cov: None,
            changes: Changes::default(),
            scroll_tree: false,
            tree_expand: None,
            rail_open: true,
            list_top: false,
            col_w: COL_W,
            col_drag: None,
            saved: None,
            head_pad: 50.0,
            mounts: HashMap::new(),
        }
    }
}

fn key(p: &str) -> String {
    norm(p).to_lowercase()
}

fn same(a: &str, b: &str) -> bool {
    key(a) == key(b)
}

fn name_of(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

/// The subfolders of `dir`, sorted, for the tree.
fn subdirs(dir: &str) -> Result<Vec<(String, String)>, String> {
    if btu_jobs::vdisk::is_virtual(dir) {
        return Ok(files::dirs_of(dir));
    }
    let rd = std::fs::read_dir(btu_shell::disk_path(dir)).map_err(|e| e.to_string())?;
    let mut v: Vec<(String, String)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let full = norm(&Path::new(dir).join(&name).to_string_lossy());
            (name, full)
        })
        .collect();
    v.sort_by_key(|d| d.0.to_lowercase());
    Ok(v)
}

/// A drive as a row of the list.
fn drive_entry(d: &drives::Drive) -> Entry {
    let root = norm(&d.root);
    use drives::DriveKind as K;
    let label = if !d.label.is_empty() {
        d.label.clone()
    } else {
        match d.kind {
            K::Fixed => "Local disk",
            K::Removable => "Removable disk",
            K::Network => "Network drive",
            K::Optical => "CD/DVD drive",
            K::RamDisk => "RAM disk",
            K::Unknown => "Drive",
        }
        .to_string()
    };
    Entry {
        name: format!("{label} ({})", root.trim_end_matches('\\')),
        full: root,
        dir: true,
        size: d.total.unwrap_or(0).saturating_sub(d.free.unwrap_or(0)),
        modified: 0,
        created: 0,
        accessed: 0,
        attrs: 0,
    }
}

/// The combined look of one path, from every job and the run history.
pub fn look(cfg: &Config, state: &State, cov: &Coverage, hits: &[Hit], e: &Entry, now: u64) -> Look {
    let mut status = cov.status(hits);
    // Left out of every backup, though no job holds it (yet).
    if matches!(status, Status::None | Status::Off) && cov.skip_listed(&e.full, e.dir, e.size) {
        status = Status::Excluded;
    }
    let mut jobs: Vec<usize> = hits
        .iter()
        .filter(|h| cov.enabled(h.job) && h.cover.backs_up())
        .map(|h| h.job)
        .collect();
    jobs.dedup();
    let last_ok = |i: usize| cfg.jobs.get(i).and_then(|j| state.last_ok.get(&j.name));
    // Did that run take this path? (A folder added to the job since did not
    // go in it. Records from before runs noted their sources don't say.)
    let in_run = |i: usize| {
        last_ok(i).is_some_and(|r| {
            r.sources.is_empty()
                || r.sources.iter().any(|s| {
                    within(&e.full, s)
                        || (e.dir && within(s, &e.full))
                        || btu_scan::partitions::parse_disk_source(s).is_some()
                })
        })
    };
    let best = jobs
        .iter()
        .copied()
        .max_by_key(|&i| (in_run(i), last_ok(i).map(|r| r.finished).unwrap_or(0)));
    let last = best.filter(|&b| in_run(b)).and_then(last_ok).map(|r| r.finished);
    let quiet = |word: &str| Look {
        status,
        color: MUTED,
        word: word.into(),
        attention: false,
        last,
        jobs: jobs.clone(),
        since: None,
        changed: None,
    };
    match status {
        Status::None => return quiet("Not backed up"),
        Status::Off => return quiet("Only by a job that is off"),
        Status::Excluded => {
            let why = hits
                .iter()
                .find(|h| cov.enabled(h.job))
                .map(|h| h.cover.word())
                .unwrap_or(Cover::Shared.word());
            return quiet(why);
        }
        Status::Backed | Status::Partly => {}
    }
    let base = if status == Status::Backed { "Backed up" } else { "Partly backed up" };
    let ok_color = if status == Status::Backed { GREEN } else { ACCENT };
    let flag = |color: Color32, word: String| Look {
        status,
        color,
        word,
        attention: true,
        last,
        jobs: jobs.clone(),
        since: None,
        changed: None,
    };
    let Some(b) = best else { return quiet(base) };
    let job = &cfg.jobs[b];
    let Some(ok) = last_ok(b) else {
        return flag(AMBER, "Not backed up yet (job never ran)".into());
    };
    if !in_run(b) {
        return flag(AMBER, "Not backed up yet (added after the last run)".into());
    }
    // A file written after the run started may not be in it.
    if !e.dir && e.modified > ok.started {
        return flag(AMBER, "Changed since last backup".into());
    }
    let (hc, ht) = job_health(job, state, now);
    if hc == RED {
        return flag(RED, format!("{base}, but {ht}"));
    }
    if hc == AMBER {
        return flag(AMBER, format!("{base} ({ht})"));
    }
    Look {
        status,
        color: ok_color,
        word: base.into(),
        attention: false,
        last,
        jobs,
        since: e.dir.then_some((b, ok.started)),
        changed: None,
    }
}

impl Look {
    /// A folder with a file written since its last backup started.
    fn mark_changed(&mut self, file: String) {
        self.color = AMBER;
        self.word = "Changed since last backup".into();
        self.attention = true;
        self.changed = Some(file);
    }
}

/// What a look through a folder found.
#[derive(Clone, Debug, PartialEq)]
enum Found {
    /// This file was written after the run started.
    Newer(String),
    Clean,
    /// Too big to look through all of it.
    TooMany,
}

/// The most files and folders one look goes through.
const LOOK_BUDGET: usize = 50_000;
/// How long an answer holds before the folder is looked at again.
const LOOK_FOR: Duration = Duration::from_secs(30);

/// Walk `dir` for a file job `job` backs up that was written after `since`.
/// Skips what the job leaves out.
fn find_newer(cov: &Coverage, job: usize, dir: &str, since: u64) -> Found {
    let backs_up = |p: &str, is_dir: bool| {
        cov.hits(p, is_dir, 0)
            .iter()
            .any(|h| h.job == job && h.cover.backs_up())
    };
    let mut todo = vec![dir.to_string()];
    let mut seen = 0usize;
    while let Some(d) = todo.pop() {
        let Ok(rd) = std::fs::read_dir(btu_shell::disk_path(&d)) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen > LOOK_BUDGET {
                return Found::TooMany;
            }
            let Ok(md) = e.metadata() else { continue };
            // From `d`: `e.path()` carries `\\?\` under an odd name.
            let full = norm(&Path::new(&d).join(e.file_name()).to_string_lossy());
            if md.is_dir() {
                if backs_up(&full, true) {
                    todo.push(full);
                }
                continue;
            }
            let modified = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            if modified > since && backs_up(&full, false) {
                return Found::Newer(full);
            }
        }
    }
    Found::Clean
}

/// A folder to look through: generation, folder, job, run start, rules.
type Ask = (u64, String, usize, u64, Arc<Coverage>, egui::Context);
/// What came back: generation, (folder key, job, run start), the answer.
type Answer = (u64, (String, usize, u64), Found);

/// Looks through backed-up folders on a thread of its own, one at a time.
#[derive(Default)]
struct Changes {
    tx: Option<mpsc::Sender<Ask>>,
    rx: Option<mpsc::Receiver<Answer>>,
    /// Bumped when the answers are dropped, so late ones are ignored.
    generation: u64,
    /// By folder key, job and run start: the answer (None while looking).
    found: HashMap<(String, usize, u64), (Option<Found>, Instant)>,
}

impl Changes {
    fn start(&mut self) {
        let (tx, rx) = mpsc::channel::<Ask>();
        let (btx, brx) = mpsc::channel();
        std::thread::Builder::new()
            .name("commander-changes".into())
            .spawn(move || {
                while let Ok((g, dir, job, since, cov, ctx)) = rx.recv() {
                    let f = find_newer(&cov, job, &dir, since);
                    if btx.send((g, (key(&dir), job, since), f)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            })
            .ok();
        self.tx = Some(tx);
        self.rx = Some(brx);
    }

    /// Forget every answer (the folders or the rules changed).
    fn clear(&mut self) {
        self.found.clear();
        self.generation += 1;
    }

    /// The answer for this folder so far; asks for one when there is none
    /// or it is old.
    fn get(&mut self, dir: &str, job: usize, since: u64, cov: &Arc<Coverage>, ctx: &egui::Context) -> Option<Found> {
        if let Some(rx) = &self.rx {
            for (g, k, f) in rx.try_iter() {
                if g == self.generation {
                    self.found.insert(k, (Some(f), Instant::now()));
                }
            }
        }
        let k = (key(dir), job, since);
        match self.found.get(&k) {
            Some((None, _)) => return None,
            Some((Some(f), at)) if at.elapsed() < LOOK_FOR => return Some(f.clone()),
            _ => {}
        }
        if self.tx.is_none() {
            self.start();
        }
        let old = self.found.get(&k).and_then(|x| x.0.clone());
        if let Some(tx) = &self.tx
            && tx.send((self.generation, dir.to_string(), job, since, cov.clone(), ctx.clone())).is_ok()
        {
            // Keep showing the old answer while looking again.
            match old {
                Some(f) => {
                    self.found.insert(k, (Some(f.clone()), Instant::now()));
                    return Some(f);
                }
                None => {
                    self.found.insert(k, (None, Instant::now()));
                }
            }
        }
        None
    }
}

impl View {
    fn coverage(&mut self, cfg: &Config) -> &Coverage {
        let mut mounts: Vec<_> = self.mounts.iter().collect();
        mounts.sort();
        let k = serde_json::to_string(&(cfg, mounts)).unwrap_or_default();
        if self.cov.as_ref().is_none_or(|(c, _)| *c != k) {
            self.cov = Some((k, Arc::new(Coverage::with_mounts(cfg, &self.mounts))));
            self.changes.clear();
        }
        &self.cov.as_ref().expect("just built").1
    }

    /// Folders: flag one with a file written since its last backup (looked
    /// for in the background; nothing changes until the answer is in).
    fn check_folder(&mut self, l: &mut Look, e: &Entry, ctx: &egui::Context) {
        let (Some((job, since)), false, true) = (l.since, l.attention, e.dir) else { return };
        let Some(cov) = self.cov.as_ref().map(|c| c.1.clone()) else { return };
        if let Some(Found::Newer(f)) = self.changes.get(&e.full, job, since, &cov, ctx) {
            l.mark_changed(f);
        }
    }

    pub fn refresh(&mut self) {
        self.dirs.clear();
        self.listing = None;
        self.changes.clear();
        self.drives = drives::list();
    }

    pub fn navigate(&mut self, to: Option<String>) {
        let to = to.map(|p| norm(&p));
        if self.folder.as_deref().map(key) == to.as_deref().map(key) {
            return;
        }
        let from = self.folder.take();
        self.back.push(from.clone());
        if self.back.len() > 100 {
            self.back.remove(0);
        }
        self.folder = to;
        self.land(from);
    }

    /// Go to the folder before this one. False when there is none.
    pub fn go_back(&mut self) -> bool {
        let Some(b) = self.back.pop() else { return false };
        let from = std::mem::replace(&mut self.folder, b);
        self.land(from);
        true
    }

    /// Just arrived in a new folder from `from`: like Explorer, select the
    /// folder we came out of when it is in this one.
    fn land(&mut self, from: Option<String>) {
        self.list_top = true;
        self.selected.clear();
        self.anchor = None;
        self.cursor = None;
        if let Some(f) = from {
            let parent = Path::new(&f).parent().map(|p| norm(&p.to_string_lossy()));
            if parent.as_deref().map(key) == self.folder.as_deref().map(key) {
                self.selected = vec![f.clone()];
                self.anchor = Some(f.clone());
                self.cursor = Some(f.clone());
                self.scroll_to = Some(f);
            }
        }
        self.reveal();
    }

    /// The folder above the open one: `Some(None)` is "This PC", `None`
    /// when this already is "This PC".
    fn parent(&self) -> Option<Option<String>> {
        self.folder
            .as_ref()
            .map(|f| Path::new(f).parent().map(|p| norm(&p.to_string_lossy())))
    }

    /// A key press: move the cursor and selection, or say what to open.
    pub fn nav(&mut self, rows: &[Row], n: Nav, shift: bool) -> Option<Act> {
        let at = self
            .cursor
            .as_ref()
            .and_then(|c| rows.iter().position(|r| same(&r.e.full, c)));
        let last = rows.len().checked_sub(1)?;
        let page = self.page.max(1);
        let to = match n {
            Nav::Open => {
                let i = at.or_else(|| match self.selected.as_slice() {
                    [one] => rows.iter().position(|r| same(&r.e.full, one)),
                    _ => None,
                })?;
                let r = &rows[i];
                return Some(if r.e.dir {
                    Act::Navigate(Some(r.e.full.clone()))
                } else {
                    Act::Path(r.e.full.clone(), PathAct::Open)
                });
            }
            Nav::Parent => return self.parent().map(Act::Navigate),
            Nav::Back => {
                self.go_back();
                return None;
            }
            Nav::All => {
                self.selected = rows.iter().map(|r| r.e.full.clone()).collect();
                return None;
            }
            Nav::Clear => {
                self.selected.clear();
                self.anchor = None;
                return None;
            }
            Nav::Refresh => {
                self.refresh();
                return None;
            }
            Nav::Up => at.map_or(last, |i| i.saturating_sub(1)),
            Nav::Down => at.map_or(0, |i| (i + 1).min(last)),
            Nav::PageUp => at.map_or(0, |i| i.saturating_sub(page)),
            Nav::PageDown => at.map_or(0, |i| (i + page).min(last)),
            Nav::Home => 0,
            Nav::End => last,
        };
        let p = rows[to].e.full.clone();
        let anchor = self
            .anchor
            .as_ref()
            .and_then(|a| rows.iter().position(|r| same(&r.e.full, a)));
        match anchor {
            Some(a) if shift => {
                let (lo, hi) = (a.min(to), a.max(to));
                self.selected = rows[lo..=hi].iter().map(|r| r.e.full.clone()).collect();
            }
            _ => {
                self.selected = vec![p.clone()];
                self.anchor = Some(p.clone());
            }
        }
        self.cursor = Some(p.clone());
        self.scroll_to = Some(p);
        None
    }

    /// Open the tree down to the open folder.
    fn reveal(&mut self) {
        if let Some(f) = &self.folder {
            let mut p = Path::new(f);
            self.open.insert(key(f));
            while let Some(parent) = p.parent() {
                self.open.insert(key(&parent.to_string_lossy()));
                p = parent;
            }
            self.scroll_tree = true;
        }
    }

    fn entries(&mut self) -> Result<Vec<Entry>, String> {
        let stale = match &self.listing {
            Some((f, _, at)) => {
                f.as_deref().map(key) != self.folder.as_deref().map(key)
                    || at.elapsed() > Duration::from_secs(5)
            }
            None => true,
        };
        if stale {
            let l = match &self.folder {
                Some(f) => details::list(f),
                None => {
                    if self.drives.is_empty() {
                        self.drives = drives::list();
                    }
                    Ok(self.drives.iter().map(drive_entry).collect())
                }
            };
            self.listing = Some((self.folder.clone(), l, Instant::now()));
        }
        match &self.listing {
            Some((_, l, _)) => l.clone(),
            None => Ok(Vec::new()),
        }
    }

    /// The rows of the open folder, filtered and sorted, with their looks.
    pub fn rows(&mut self, cfg: &Config, state: &State, ctx: &egui::Context) -> (Vec<Row>, Option<String>) {
        let now = now_secs();
        let (all, err) = match self.entries() {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let f = self.filter.trim().to_lowercase();
        let (show, hidden) = (self.show, self.show_hidden);
        let drive_list = self.folder.is_none();
        self.coverage(cfg);
        let cov = self.cov.as_ref().expect("just built").1.clone();
        let mut rows: Vec<Row> = all
            .into_iter()
            .filter(|e| hidden || e.attrs & (HIDDEN | SYSTEM) == 0)
            .filter(|e| f.is_empty() || e.name.to_lowercase().contains(&f))
            .map(|e| {
                let hits = cov.hits(&e.full, e.dir, e.size);
                let mut look = look(cfg, state, &cov, &hits, &e, now);
                self.check_folder(&mut look, &e, ctx);
                let bytes = if e.dir && !drive_list {
                    sizes::get(&e.full).map(|s| s.bytes)
                } else {
                    Some(e.size)
                };
                Row { e, hits, look, bytes }
            })
            .filter(|r| match show {
                Show::All => true,
                Show::NotBacked => !matches!(r.look.status, Status::Backed | Status::Partly),
                Show::Backed => matches!(r.look.status, Status::Backed | Status::Partly),
                Show::Attention => r.look.attention,
            })
            .collect();
        let rank = |s: Status| match s {
            Status::None => 0,
            Status::Off => 1,
            Status::Excluded => 2,
            Status::Partly => 3,
            Status::Backed => 4,
        };
        let (by, desc) = (self.sort, self.descending);
        rows.sort_by(|a, b| {
            let o = match by {
                Sort::Name => a.e.name.to_lowercase().cmp(&b.e.name.to_lowercase()),
                Sort::Size => a.bytes.cmp(&b.bytes),
                Sort::Modified => a.e.modified.cmp(&b.e.modified),
                Sort::Status => (rank(a.look.status), !a.look.attention)
                    .cmp(&(rank(b.look.status), !b.look.attention)),
                Sort::Last => a.look.last.cmp(&b.look.last),
            };
            let o = if desc { o.reverse() } else { o };
            b.e.dir.cmp(&a.e.dir).then(o)
        });
        (rows, err)
    }

    fn click(&mut self, rows: &[Row], path: &str, mods: egui::Modifiers) {
        if mods.shift
            && let Some(a) = &self.anchor
            && let Some(i) = rows.iter().position(|r| same(&r.e.full, a))
            && let Some(j) = rows.iter().position(|r| same(&r.e.full, path))
        {
            let (lo, hi) = (i.min(j), i.max(j));
            self.selected = rows[lo..=hi].iter().map(|r| r.e.full.clone()).collect();
            self.cursor = Some(path.to_string());
            return;
        }
        self.cursor = Some(path.to_string());
        if mods.command || mods.ctrl {
            if let Some(i) = self.selected.iter().position(|s| same(s, path)) {
                self.selected.remove(i);
            } else {
                self.selected.push(path.to_string());
            }
        } else {
            self.selected = vec![path.to_string()];
        }
        self.anchor = Some(path.to_string());
    }

    /// Select these, the cursor on the last one (for the control API).
    pub fn select(&mut self, paths: Vec<String>) {
        self.anchor = paths.first().cloned();
        self.cursor = paths.last().cloned();
        self.scroll_to = self.cursor.clone();
        self.selected = paths;
    }

    fn is_selected(&self, path: &str) -> bool {
        self.selected.iter().any(|s| same(s, path))
    }

    /// What an action applies to: the selection, or the open folder.
    fn targets(&self) -> Vec<String> {
        if !self.selected.is_empty() {
            self.selected.clone()
        } else {
            self.folder.iter().cloned().collect()
        }
    }
}

/// A small status mark: filled for backed up, a ring when not, a dash when
/// excluded, half for partly.
fn mark(ui: &mut egui::Ui, l: &Look) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::hover());
    paint_mark(ui.painter(), r.center(), l);
    resp
}

/// [`mark`], painted at `c`.
fn paint_mark(p: &egui::Painter, c: egui::Pos2, l: &Look) {
    match l.status {
        Status::Backed => {
            p.circle_filled(c, 5.5, l.color);
        }
        Status::Partly => {
            p.circle_stroke(c, 5.0, egui::Stroke::new(1.6, l.color));
            p.circle_filled(c, 2.6, l.color);
        }
        Status::Excluded => {
            p.circle_stroke(c, 5.0, egui::Stroke::new(1.4, MUTED));
            p.line_segment(
                [c + egui::vec2(-3.4, 3.4), c + egui::vec2(3.4, -3.4)],
                egui::Stroke::new(1.4, MUTED),
            );
        }
        Status::Off | Status::None => {
            p.circle_stroke(c, 5.0, egui::Stroke::new(1.2, Color32::from_gray(95)));
        }
    }
}

/// Diagonal stripes over `r`: the mark of something a job leaves out, so
/// excluded rows stand apart at a glance.
fn hatch(r: egui::Rect) -> egui::Shape {
    let stroke = egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(150, 155, 166, 34));
    let mut v = vec![egui::Shape::rect_filled(r, 3, Color32::from_rgba_unmultiplied(0, 0, 0, 70))];
    let h = r.height();
    let mut x = r.left() - h;
    while x < r.right() {
        // The 45 degree line from (x, bottom) to (x + h, top), cut to `r`.
        let t0 = ((r.left() - x) / h).max(0.0);
        let t1 = ((r.right() - x) / h).min(1.0);
        let at = |t: f32| egui::pos2(x + t * h, r.bottom() - t * h);
        v.push(egui::Shape::line_segment([at(t0), at(t1)], stroke));
        x += 7.0;
    }
    egui::Shape::Vec(v)
}

/// Each job's own colour, by its place in the job file, kept apart from the
/// status colours (green, amber, red).
fn job_color(i: usize) -> Color32 {
    const P: [Color32; 8] = [
        Color32::from_rgb(167, 139, 250), // violet
        Color32::from_rgb(45, 212, 191),  // teal
        Color32::from_rgb(244, 114, 182), // pink
        Color32::from_rgb(56, 189, 248),  // sky
        Color32::from_rgb(251, 146, 60),  // orange
        Color32::from_rgb(190, 242, 100), // lime
        Color32::from_rgb(129, 140, 248), // indigo
        Color32::from_rgb(232, 121, 249), // fuchsia
    ];
    P[i % P.len()]
}

fn cover_color(c: Cover) -> Color32 {
    match c {
        Cover::Whole => GREEN,
        Cover::Part => ACCENT,
        _ => MUTED,
    }
}

/// One rail per enabled job, always in the same place, so a job's rail runs
/// down every row it covers and a second job nested inside shows as a
/// second rail starting where it starts. Solid: backed up; faint: some of
/// what is inside; dashed: inside the job but left out.
fn rails(ui: &mut egui::Ui, app: &App, hits: &[Hit], row_h: f32) {
    const SLOT: f32 = 8.0;
    let on: Vec<usize> = (0..app.cfg.jobs.len()).filter(|&i| app.cfg.jobs[i].enabled).collect();
    if on.is_empty() {
        return;
    }
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(SLOT * on.len() as f32 + 2.0, row_h), Sense::hover());
    // Reach into the gap between rows, so a rail reads as one line.
    let gap = ui.spacing().item_spacing.y / 2.0 + 0.5;
    let (top, bottom) = (rect.top() - gap, rect.bottom() + gap);
    let p = ui.painter();
    let mut tip = Vec::new();
    for (slot, &i) in on.iter().enumerate() {
        let Some(h) = hits.iter().find(|h| h.job == i) else { continue };
        let c = job_color(i);
        let x = rect.left() + 1.0 + SLOT * slot as f32 + SLOT / 2.0;
        match h.cover {
            Cover::Whole => {
                p.line_segment([egui::pos2(x, top), egui::pos2(x, bottom)], egui::Stroke::new(4.0, c));
            }
            Cover::Part => {
                p.line_segment(
                    [egui::pos2(x, top), egui::pos2(x, bottom)],
                    egui::Stroke::new(4.0, c.gamma_multiply(0.3)),
                );
            }
            _ => {
                let mut y = top + 1.0;
                while y < bottom {
                    p.line_segment(
                        [egui::pos2(x, y), egui::pos2(x, (y + 3.0).min(bottom))],
                        egui::Stroke::new(3.0, c.gamma_multiply(0.6)),
                    );
                    y += 6.0;
                }
            }
        }
        tip.push(format!("{}: {}", app.cfg.jobs[i].name, h.cover.word()));
    }
    if !tip.is_empty() {
        resp.on_hover_text(tip.join("\n"));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChipKind {
    /// The job's source is right here.
    Starts,
    Backs,
    Part,
    Excluded,
}

/// A job's name in its colour: filled where its source starts, tinted where
/// it backs up, plain for part, struck through where it leaves this out.
fn chip(ui: &mut egui::Ui, app: &App, i: usize, kind: ChipKind) -> egui::Response {
    let j = &app.cfg.jobs[i];
    let c = job_color(i);
    let name = if j.kind == Kind::Partition {
        format!(" {} {} ", icon::DISC, j.name)
    } else {
        format!(" {} ", j.name)
    };
    let t = RichText::new(name).size(11.5);
    let t = match kind {
        ChipKind::Starts => t.color(Color32::from_gray(18)).background_color(c).strong(),
        ChipKind::Backs => t.color(c).background_color(c.gamma_multiply(0.2)),
        ChipKind::Part => t.color(c.gamma_multiply(0.75)),
        ChipKind::Excluded => t.color(MUTED).strikethrough(),
    };
    ui.add(egui::Label::new(t).selectable(false))
}

/// Every enabled job that has a say about `path`, as chips.
fn job_chips(ui: &mut egui::Ui, app: &App, hits: &[Hit], path: &str) {
    ui.spacing_mut().item_spacing.x = 4.0;
    for h in hits.iter().filter(|h| app.cfg.jobs[h.job].enabled) {
        let kind = match h.cover {
            Cover::Whole | Cover::Part if same(&h.source, path) => ChipKind::Starts,
            Cover::Whole => ChipKind::Backs,
            Cover::Part => ChipKind::Part,
            _ => ChipKind::Excluded,
        };
        chip(ui, app, h.job, kind).on_hover_text(h.cover.word());
    }
}

/// A job's name in its colour, for the details pane.
fn job_name(ui: &mut egui::Ui, app: &App, j: &Job) {
    let i = app.cfg.jobs.iter().position(|x| x.name == j.name).unwrap_or(0);
    let c = if j.enabled { job_color(i) } else { MUTED };
    let (r, _) = ui.allocate_exact_size(egui::vec2(4.0, 14.0), Sense::hover());
    ui.painter().rect_filled(r, 1.0, c);
    if j.kind == Kind::Partition {
        ui.label(RichText::new(icon::DISC).color(c));
    }
    ui.label(RichText::new(&j.name).family(style::semibold()).color(c));
}

/// Exclude, or include again, `paths` in `j`.
fn exclude_buttons(ui: &mut egui::Ui, j: &Job, h: &Hit, paths: &[String], acts: &mut Vec<Act>) {
    if h.cover.backs_up() {
        if ui.button(style::label(icon::BLOCK, "Exclude")).clicked() {
            acts.push(Act::Exclude(j.name.clone(), paths.to_vec()));
        }
    } else if h.cover == Cover::Unticked && ui.button(style::label(icon::UNDO, "Include again")).clicked() {
        acts.push(Act::Include(j.name.clone(), paths.to_vec()));
    }
}

/// [`cell`], for several widgets.
fn cell_ui(ui: &mut egui::Ui, w: f32, h: f32, add: impl FnOnce(&mut egui::Ui)) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    add(&mut child);
}

/// `widget` in a cell exactly `w` wide: anything wider is clipped, so the
/// columns after it stay lined up.
fn cell(ui: &mut egui::Ui, w: f32, h: f32, widget: impl egui::Widget) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child.add(widget)
}

/// The right-click menu for `paths` (the selection, or the row clicked).
fn context_menu(ui: &mut egui::Ui, cfg: &Config, cov: &Coverage, paths: &[String], acts: &mut Vec<Act>) {
    ui.set_min_width(240.0);
    let one = paths.len() == 1;
    let first = paths.first().cloned().unwrap_or_default();
    let dir = one && btu_shell::disk_path(&first).is_dir();
    ui.weak(if one { first.clone() } else { format!("{} items", paths.len()) });
    ui.separator();
    let all_hits: Vec<Hit> = paths
        .iter()
        .flat_map(|p| cov.hits(p, btu_shell::disk_path(p).is_dir(), 0))
        .collect();
    let mut backing: Vec<usize> = all_hits
        .iter()
        .filter(|h| cov.enabled(h.job) && h.cover.backs_up())
        .map(|h| h.job)
        .collect();
    backing.sort();
    backing.dedup();
    let mut sayers: Vec<usize> = all_hits.iter().map(|h| h.job).collect();
    sayers.sort();
    sayers.dedup();
    let mut push = |ui: &mut egui::Ui, a: Act| {
        acts.push(a);
        ui.close();
    };

    if ui
        .add_enabled(!backing.is_empty(), egui::Button::new(style::label(icon::PLAY, "Back up now")))
        .clicked()
    {
        push(ui, Act::BackUp(paths.to_vec()));
    }
    if ui.button(style::label(icon::ADD, "New backup job from this...")).clicked() {
        push(ui, Act::NewJob(paths.to_vec()));
    }
    let addable: Vec<&Job> = cfg
        .jobs
        .iter()
        .filter(|j| !j.kind.one_source())
        .filter(|j| {
            let sel = j.selection();
            !paths.iter().all(|p| sel.check(p) == btu_jobs::selection::Check::On)
        })
        .collect();
    ui.add_enabled_ui(!addable.is_empty(), |ui| {
        ui.menu_button(style::label(icon::LIBRARY, "Add to job"), |ui| {
            for j in &addable {
                if ui.button(&j.name).clicked() {
                    push(ui, Act::AddTo(j.name.clone(), paths.to_vec()));
                }
            }
        });
    });
    if !sayers.is_empty() {
        ui.separator();
        let backs = |i: usize| backing.contains(&i);
        if backing.len() > 1 {
            ui.menu_button(style::label(icon::PLAY, "Run one job"), |ui| {
                for &i in &backing {
                    if ui.button(&cfg.jobs[i].name).clicked() {
                        push(ui, Act::RunJob(cfg.jobs[i].name.clone()));
                    }
                }
            });
        }
        // Not a job whose every folder is in the selection: that would leave
        // it nothing (switch it off instead).
        let keeps_some = |i: usize| {
            cfg.jobs[i]
                .selection()
                .sources
                .iter()
                .any(|s| !paths.iter().any(|p| within(s, p)))
        };
        let excl: Vec<usize> = sayers
            .iter()
            .copied()
            .filter(|&i| backs(i) && keeps_some(i))
            .collect();
        if !excl.is_empty() {
            ui.menu_button(style::label(icon::BLOCK, "Exclude from job"), |ui| {
                for i in excl {
                    if ui.button(&cfg.jobs[i].name).clicked() {
                        push(ui, Act::Exclude(cfg.jobs[i].name.clone(), paths.to_vec()));
                    }
                }
            });
        }
        let inc: Vec<usize> = all_hits
            .iter()
            .filter(|h| h.cover == Cover::Unticked)
            .map(|h| h.job)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if !inc.is_empty() {
            ui.menu_button(style::label(icon::UNDO, "Include again in job"), |ui| {
                for i in inc {
                    if ui.button(&cfg.jobs[i].name).clicked() {
                        push(ui, Act::Include(cfg.jobs[i].name.clone(), paths.to_vec()));
                    }
                }
            });
        }
        ui.menu_button(style::label(icon::HISTORY, "Restore / find in backup"), |ui| {
            for &i in &sayers {
                let j = &cfg.jobs[i];
                let copy = all_hits
                    .iter()
                    .find(|h| h.job == i)
                    .filter(|_| one)
                    .and_then(|h| coverage::copy_of(j, &h.source, &first))
                    .map(|p| p.to_string_lossy().into_owned());
                match copy {
                    Some(c) => {
                        if ui.button(format!("{}: open the backed-up copy", j.name)).clicked() {
                            push(ui, Act::OpenCopy(c));
                        }
                    }
                    None => {
                        if ui.button(format!("{}: open in Restore", j.name)).clicked() {
                            push(ui, Act::Restore(j.name.clone()));
                        }
                    }
                }
            }
        });
        ui.menu_button(style::label(icon::EDIT, "Edit job"), |ui| {
            for &i in &sayers {
                if ui.button(&cfg.jobs[i].name).clicked() {
                    push(ui, Act::EditJob(cfg.jobs[i].name.clone()));
                }
            }
        });
    }
    if one {
        ui.separator();
        let skipped = cfg.skip.paths.iter().any(|p| same(p, &first));
        for act in menu::path_items(dir, skipped) {
            if matches!(act, PathAct::Skip | PathAct::Unskip) {
                ui.separator();
            }
            if ui.button(act.label(dir)).clicked() {
                push(ui, Act::Path(first.clone(), act));
            }
        }
    }
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let mut v = std::mem::take(&mut app.commander);
    let dir = app.store.dir();
    v.sync_layout(ctx, &dir);
    let mut acts = Vec::new();
    draw(&mut v, app, ui, &mut acts);
    v.sync_layout(ctx, &dir);
    app.commander = v;
    for a in acts {
        match apply(app, ctx, a) {
            Ok(m) if !m.is_empty() => app.toast(m, true),
            Ok(_) => {}
            Err(e) => app.toast(e, false),
        }
    }
}

fn draw(v: &mut View, app: &App, ui: &mut egui::Ui, acts: &mut Vec<Act>) {
    let now = now_secs();
    let busy = app.busy();
    let ctx = ui.ctx().clone();
    read_partitions(app, &ctx);
    v.mounts = disk_mounts(app);
    let (mut rows, mut err) = v.rows(&app.cfg, &app.state, &ctx);

    // The keyboard, like Explorer's, when nothing is being typed and no
    // menu is open.
    if !ctx.egui_wants_keyboard_input() && !egui::Popup::is_any_open(&ctx) {
        let (keys, shift) = ctx.input(|i| {
            use egui::Key as K;
            let alt = i.modifiers.alt;
            let mut k = Vec::new();
            for (key, n) in [
                (K::ArrowUp, if alt { Nav::Parent } else { Nav::Up }),
                (K::ArrowDown, Nav::Down),
                (K::PageUp, Nav::PageUp),
                (K::PageDown, Nav::PageDown),
                (K::Home, Nav::Home),
                (K::End, Nav::End),
                (K::Enter, Nav::Open),
                (K::Backspace, Nav::Parent),
                (K::Escape, Nav::Clear),
                (K::F5, Nav::Refresh),
            ] {
                if i.key_pressed(key) {
                    k.push(n);
                }
            }
            if alt && i.key_pressed(K::ArrowLeft) {
                k.push(Nav::Back);
            }
            if i.modifiers.command && i.key_pressed(K::A) {
                k.push(Nav::All);
            }
            (k, i.modifiers.shift)
        });
        let refresh = keys.contains(&Nav::Refresh);
        let before = v.folder.clone();
        for n in keys {
            if let Some(a) = v.nav(&rows, n, shift) {
                acts.push(a);
            }
        }
        if refresh || v.folder.as_deref().map(key) != before.as_deref().map(key) {
            (rows, err) = v.rows(&app.cfg, &app.state, &ctx);
        }
    }

    // Toolbar.
    ui.horizontal(|ui| {
        style::heading(ui, icon::SHIELD, "Backup commander");
        ui.add_space(12.0);
        if ui
            .add_enabled(!v.back.is_empty(), egui::Button::new(icon::UNDO))
            .on_hover_text("Back (Alt+Left)")
            .clicked()
        {
            v.go_back();
        }
        let parent = v.parent();
        if ui
            .add_enabled(parent.is_some(), egui::Button::new(icon::UP))
            .on_hover_text("Up one folder (Backspace)")
            .clicked()
            && let Some(p) = parent
        {
            acts.push(Act::Navigate(p));
        }
        if style::icon_button(ui, icon::REFRESH, "Read the drives and folders again (F5)").clicked() {
            v.refresh();
        }
        if v.path_edit_for.as_ref() != Some(&v.folder) {
            v.path_edit = v.folder.clone().unwrap_or_else(|| "This PC".into());
            v.path_edit_for = Some(v.folder.clone());
        }
        let r = ui.add(
            egui::TextEdit::singleline(&mut v.path_edit)
                .desired_width((ui.available_width() - 420.0).max(200.0)),
        );
        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            let t = v.path_edit.trim().to_string();
            if t.is_empty() || t.eq_ignore_ascii_case("this pc") {
                acts.push(Act::Navigate(None));
            } else if btu_shell::disk_path(&t).is_dir() {
                acts.push(Act::Navigate(Some(t)));
            } else {
                v.path_edit_for = None;
            }
        }
        ui.label(RichText::new(icon::SEARCH).color(MUTED));
        ui.add(
            egui::TextEdit::singleline(&mut v.filter)
                .desired_width(130.0),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let targets = v.targets();
            let cov = v.cov.as_ref().map(|c| &c.1);
            let can = !busy
                && cov.is_some_and(|c| {
                    targets.iter().any(|p| {
                        c.hits(p, btu_shell::disk_path(p).is_dir(), 0)
                            .iter()
                            .any(|h| c.enabled(h.job) && h.cover.backs_up())
                    })
                });
            if style::primary(ui, can, icon::PLAY, "Back up now")
                .clicked()
            {
                acts.push(Act::BackUp(targets.clone()));
            }
            if style::button(ui, icon::ADD, "New job")
                .clicked()
            {
                acts.push(Act::NewJob(targets));
            }
        });
    });

    // View options, legend and a count of what is shown.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new("Show").color(MUTED));
        for (s, text) in [
            (Show::All, "Everything"),
            (Show::NotBacked, "Not backed up"),
            (Show::Backed, "Backed up"),
            (Show::Attention, "Needs a look"),
        ] {
            if ui.add(egui::Button::new(text).selected(v.show == s)).clicked() {
                v.show = s;
            }
        }
        ui.separator();
        for (on, text, hover) in [
            (&mut v.show_hidden, "Hidden files", "Show hidden and system files"),
            (&mut v.show_dates, "Dates", "Show the Modified column"),
            (&mut v.info_pane, "Details pane", "Show the pane on the right"),
        ] {
            if ui.add(egui::Button::new(text).selected(*on)).on_hover_text(hover).clicked() {
                *on = !*on;
            }
        }
        ui.separator();
        sizes::controls(ui, v.folder.as_deref());
        ui.separator();
        for (st, color, text) in [
            (Status::Backed, GREEN, "Backed up"),
            (Status::Partly, ACCENT, "Partly"),
            (Status::Backed, AMBER, "Needs a look"),
            (Status::Backed, RED, "Job failed"),
            (Status::Excluded, MUTED, "Excluded"),
            (Status::None, MUTED, "Not backed up"),
        ] {
            mark(
                ui,
                &Look {
                    status: st,
                    color,
                    word: String::new(),
                    attention: false,
                    last: None,
                    jobs: Vec::new(),
                    since: None,
                    changed: None,
                },
            );
            let t = RichText::new(text).size(11.5).color(MUTED);
            if st == Status::Excluded {
                // Under the label, so the stripes sit behind the text.
                let under = ui.painter().add(egui::Shape::Noop);
                let r = ui.label(t.strikethrough()).rect.expand2(egui::vec2(3.0, 1.0));
                ui.painter().set(under, hatch(r));
            } else {
                ui.label(t);
            }
        }
        if app.cfg.jobs.iter().any(|j| j.enabled) {
            ui.separator();
            for (i, _) in app.cfg.jobs.iter().enumerate().filter(|(_, j)| j.enabled) {
                chip(ui, app, i, ChipKind::Backs);
            }
        }
    });
    let n = |f: &dyn Fn(&Row) -> bool| rows.iter().filter(|r| f(r)).count();
    let backed = n(&|r| r.look.status == Status::Backed);
    let partly = n(&|r| r.look.status == Status::Partly);
    let attention = n(&|r| r.look.attention);
    let not = rows.len() - backed - partly;
    let here = v.folder.as_deref().and_then(sizes::get).map(|s| format!(" \u{00B7} {} here", human_bytes(s.bytes))).unwrap_or_default();
    ui.label(
        RichText::new(format!(
            "{} items: {backed} backed up, {partly} partly, {not} not backed up or excluded{}{here}",
            rows.len(),
            if attention > 0 { format!(", {attention} need a look") } else { String::new() }
        ))
        .size(11.5)
        .color(MUTED),
    );
    ui.add_space(2.0);

    // Details of the selection on the right.
    if v.info_pane {
        egui::Panel::right("cmd_info")
            .default_size(380.0)
            .min_size(280.0)
            .resizable(true)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("cmd_info_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| info(v, app, &rows, ui, acts, now));
            });
    }

    // The list.
    if let Some(e) = err {
        ui.colored_label(RED, format!("Can't open this folder: {e}"));
    }
    list(v, app, &rows, ui, acts, now);
}

/// One row of the folder tree.
struct TRow {
    depth: usize,
    name: String,
    full: String,
    drive: bool,
}

/// The tree's rows: This PC, the drives (and virtual disks the jobs use),
/// and every open folder, reading folders as they are opened.
fn tree_rows(v: &mut View, app: &App) -> Vec<TRow> {
    if v.drives.is_empty() {
        v.drives = drives::list();
    }
    // Virtual disks the jobs back up from show as drives of their own.
    let vroots: Vec<String> = btu_jobs::vdisk::disk_files(app.cfg.jobs.iter().flat_map(|j| j.sources.iter()))
        .into_iter()
        .map(|f| norm(&f))
        .collect();
    // Read every open folder.
    let mut todo: Vec<String> = v.drives.iter().map(|d| norm(&d.root)).chain(vroots.iter().cloned()).collect();
    while let Some(d) = todo.pop() {
        if !v.open.contains(&key(&d)) {
            continue;
        }
        let l = v.dirs.entry(key(&d)).or_insert_with(|| subdirs(&d));
        if let Ok(l) = l {
            todo.extend(l.iter().map(|x| x.1.clone()));
        }
    }
    fn push(v: &View, k: &str, depth: usize, out: &mut Vec<TRow>) {
        if let Some(Ok(l)) = v.dirs.get(k) {
            for (name, full) in l {
                out.push(TRow { depth, name: name.clone(), full: full.clone(), drive: false });
                let kk = key(full);
                if v.open.contains(&kk) {
                    push(v, &kk, depth + 1, out);
                }
            }
        }
    }
    let mut rows = vec![TRow { depth: 0, name: "This PC".into(), full: String::new(), drive: false }];
    for d in &v.drives {
        let root = norm(&d.root);
        rows.push(TRow { depth: 1, name: drive_entry(d).name, full: root.clone(), drive: true });
        if v.open.contains(&key(&root)) {
            push(v, &key(&root), 2, &mut rows);
        }
    }
    for f in &vroots {
        rows.push(TRow { depth: 1, name: format!("{} (virtual disk)", name_of(f)), full: f.clone(), drive: true });
        if v.open.contains(&key(f)) {
            push(v, &key(f), 2, &mut rows);
        }
    }
    rows
}

/// The commander's folder tree, drawn in the window's side rail under the
/// Backup commander item: a status mark, the folder, and its size once
/// scanned. Clicking a folder opens it in the commander; right-click for
/// the same menu as the list. `page_open`: the commander is the page shown
/// (so its open folder is highlighted). Returns true when the commander
/// page should be shown.
pub fn rail(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context, row_h: f32, page_open: bool) -> bool {
    let mut v = std::mem::take(&mut app.commander);
    let dir = app.store.dir();
    v.sync_layout(ctx, &dir);
    v.mounts = disk_mounts(app);
    v.coverage(&app.cfg);
    let mut acts = Vec::new();
    let show = rail_rows(&mut v, app, ui, row_h, page_open, &mut acts);
    v.sync_layout(ctx, &dir);
    app.commander = v;
    for a in acts {
        match apply(app, ctx, a) {
            Ok(m) if !m.is_empty() => app.toast(m, true),
            Ok(_) => {}
            Err(e) => app.toast(e, false),
        }
    }
    show
}

fn rail_rows(v: &mut View, app: &App, ui: &mut egui::Ui, row_h: f32, page_open: bool, acts: &mut Vec<Act>) -> bool {
    let rows = tree_rows(v, app);
    let cov = v.cov.as_ref().map(|c| c.1.clone());
    let now = now_secs();
    let scroll = page_open && std::mem::take(&mut v.scroll_tree);
    // A folder just expanded: its row, and the row after its subfolders
    // (the end of the list when it is the last).
    let opened = v.tree_expand.take().and_then(|e| {
        let i = rows.iter().position(|r| !r.full.is_empty() && same(&r.full, &e))?;
        let end = rows[i + 1..].iter().position(|r| r.depth <= rows[i].depth).map_or(rows.len() - 1, |n| i + 1 + n);
        Some((i, end))
    });
    let mut opened_top = None;
    let mut toggle = None;
    let mut show = false;
    for (i, r) in rows.iter().enumerate() {
        let pc = r.full.is_empty();
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h), Sense::click());
        match opened {
            Some((at, _)) if at == i => opened_top = Some(rect),
            Some((_, end)) if end == i => {
                if let Some(top) = opened_top {
                    super::chrome::show_opened(ui, top, rect.bottom());
                }
            }
            _ => {}
        }
        let here = page_open
            && match (&v.folder, pc) {
                (None, true) => true,
                (Some(f), false) => same(f, &r.full),
                _ => false,
            };
        let p = ui.painter();
        if here {
            p.rect_filled(rect, 6, ACCENT_BG);
        } else if resp.hovered() {
            p.rect_filled(rect, 6, style::SURFACE);
        }
        let x = rect.left() + 14.0 + r.depth as f32 * 12.0;
        let y = rect.center().y;
        if !pc {
            let open = v.open.contains(&key(&r.full));
            let chev = egui::Rect::from_center_size(egui::pos2(x + 6.0, y), egui::vec2(14.0, row_h.min(22.0)));
            let cr = ui.interact(chev, egui::Id::unique(("cmd_rail_chevron", &r.full)), Sense::click());
            let col = if cr.hovered() { style::TEXT } else { MUTED.gamma_multiply(0.8) };
            ui.painter().text(
                chev.center(),
                egui::Align2::CENTER_CENTER,
                if open { icon::CHEVRON_DOWN } else { icon::CHEVRON_RIGHT },
                egui::FontId::proportional(8.0),
                col,
            );
            if cr.clicked() {
                toggle = Some(r.full.clone());
            }
        }
        let mut out = false;
        let mut word = String::new();
        if !pc && let Some(cov) = &cov {
            let hits = cov.hits(&r.full, true, 0);
            let e = Entry {
                name: r.name.clone(),
                full: r.full.clone(),
                dir: true,
                size: 0,
                modified: 0,
                created: 0,
                accessed: 0,
                attrs: 0,
            };
            let mut l = look(&app.cfg, &app.state, cov, &hits, &e, now);
            v.check_folder(&mut l, &e, ui.ctx());
            paint_mark(ui.painter(), egui::pos2(x + 19.0, y), &l);
            out = l.status == Status::Excluded;
            word = l.word;
        }
        let (ic, ic_c) = if pc || r.drive { (icon::DRIVE, ACCENT) } else { (icon::FOLDER, AMBER) };
        let ic_x = if pc { x + 6.0 } else { x + 36.0 };
        ui.painter().text(
            egui::pos2(ic_x, y),
            egui::Align2::CENTER_CENTER,
            ic,
            egui::FontId::proportional(13.0),
            if out { ic_c.gamma_multiply(0.55) } else { ic_c },
        );
        let size = (!pc).then(|| sizes::get(&r.full)).flatten();
        let text_right = rect.right() - if size.is_some() { 62.0 } else { 6.0 };
        let name_rect = egui::Rect::from_min_max(egui::pos2(ic_x + 11.0, rect.top()), egui::pos2(text_right, rect.bottom()));
        let col = if here {
            Color32::WHITE
        } else if out {
            MUTED.gamma_multiply(0.7)
        } else {
            style::TEXT
        };
        let font = egui::FontId::proportional(13.0);
        let galley = ui.painter().layout_no_wrap(r.name.clone(), font, col);
        let at = egui::pos2(name_rect.left(), y - galley.size().y / 2.0);
        if out {
            let w = galley.size().x.min(name_rect.width());
            ui.painter().with_clip_rect(name_rect).hline(
                at.x..=at.x + w,
                y,
                egui::Stroke::new(1.0, col),
            );
        }
        ui.painter().with_clip_rect(name_rect).galley(at, galley, col);
        if let Some(s) = size {
            ui.painter().text(
                egui::pos2(rect.right() - 6.0, y),
                egui::Align2::RIGHT_CENTER,
                human_bytes(s.bytes),
                egui::FontId::proportional(11.0),
                sizes::color(s.bytes),
            );
        }
        if scroll && here && !ui.clip_rect().contains_rect(rect) {
            resp.scroll_to_me(Some(egui::Align::Center));
        }
        if resp.clicked() {
            acts.push(Act::Navigate((!pc).then(|| r.full.clone())));
            show = true;
        }
        let tip = match size {
            Some(s) if word.is_empty() => format!("{}\n{}", r.full, sizes::describe(&s)),
            Some(s) => format!("{}\n{word}\n{}", r.full, sizes::describe(&s)),
            None if word.is_empty() => r.name.clone(),
            None => format!("{}\n{word}", r.full),
        };
        let resp = resp.on_hover_text(tip);
        if !pc && let Some(cov) = &cov {
            let p = vec![r.full.clone()];
            resp.context_menu(|ui| context_menu(ui, &app.cfg, cov, &p, acts));
        }
    }
    if let Some(t) = toggle {
        let k = key(&t);
        if !v.open.remove(&k) {
            v.open.insert(k);
            v.tree_expand = Some(t);
        }
    }
    show
}

/// The Size cell: the size, with a bar behind it for its share of the open
/// folder (when that has been scanned and bars are on).
fn size_cell(ui: &mut egui::Ui, w: f32, h: f32, r: &Row, of: Option<u64>, drive: bool, dim: &dyn Fn(Color32) -> Color32) {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), Sense::hover());
    let Some(b) = r.bytes else { return };
    let p = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    if !drive
        && sizes::bars()
        && let Some(f) = sizes::share(b, of)
    {
        let bar = egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 3.0), egui::vec2((rect.width() - 4.0) * f, rect.height() - 6.0));
        p.rect_filled(bar, 3, ACCENT.gamma_multiply(0.28));
    }
    let c = if r.e.dir && !drive { sizes::color(b) } else { MUTED };
    p.text(
        rect.right_center() - egui::vec2(8.0, 0.0),
        egui::Align2::RIGHT_CENTER,
        human_bytes(b),
        egui::FontId::proportional(12.5),
        dim(c),
    );
    if r.e.dir
        && !drive
        && let Some(s) = sizes::get(&r.e.full)
    {
        resp.on_hover_text(sizes::describe(&s));
    }
}

fn list(v: &mut View, app: &App, rows: &[Row], ui: &mut egui::Ui, acts: &mut Vec<Act>, now: u64) {
    let w = ui.available_width();
    let mut cols: Vec<(Option<Sort>, &str, usize)> = vec![
        (Some(Sort::Name), "Name", COL_NAME),
        (Some(Sort::Size), "Size", COL_SIZE),
    ];
    if v.show_dates {
        cols.push((Some(Sort::Modified), "Modified", COL_MODIFIED));
    }
    cols.extend([
        (Some(Sort::Status), "Backup status", COL_STATUS),
        (None, "Jobs", COL_JOBS),
        (Some(Sort::Last), "Last backup", COL_LAST),
        (None, "Backed up to", COL_DEST),
    ]);
    let cw = v.col_w;
    let fixed: f32 =
        cols.iter().filter(|c| c.2 != COL_NAME).map(|c| cw[c.2]).sum::<f32>() + 60.0 + cols.len() as f32 * 6.0;
    let name_w = if cw[COL_NAME] > 0.0 { cw[COL_NAME] } else { (w - fixed).max(140.0) };
    let gap = ui.spacing().item_spacing.x;
    let row_h = ui.spacing().interact_size.y;
    // The open folder's size, which each row's bar is a share of.
    let folder_bytes = v.folder.as_deref().and_then(sizes::get).map(|s| s.bytes);
    egui::ScrollArea::horizontal()
        .id_salt("cmd_list_h")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut head_name_x = None;
            let mut row_name_x = None;
            ui.horizontal(|ui| {
                ui.add_space(v.head_pad);
                for (s, text, c) in &cols {
                    let width = if *c == COL_NAME { name_w } else { cw[*c] };
                    let arrow = match s {
                        Some(s) if v.sort == *s => {
                            if v.descending { " \u{25BC}" } else { " \u{25B2}" }
                        }
                        _ => "",
                    };
                    let r = cell(
                        ui,
                        width,
                        18.0,
                        egui::Label::new(RichText::new(format!("{text}{arrow}")).strong().size(11.5))
                            .truncate()
                            .sense(Sense::click()),
                    );
                    if *c == COL_NAME {
                        head_name_x = Some(r.rect.left());
                    }
                    if r.clicked()
                        && let Some(s) = s
                    {
                        if v.sort == *s {
                            v.descending = !v.descending;
                        } else {
                            v.sort = *s;
                            v.descending = matches!(s, Sort::Size | Sort::Modified | Sort::Last);
                        }
                    }
                    // Drag the gap after a column to resize it; double-click resets it.
                    let x = r.rect.right() + gap / 2.0;
                    let grip = egui::Rect::from_x_y_ranges(x - 4.0..=x + 4.0, r.rect.y_range());
                    let h = ui.interact(grip, egui::Id::unique(("cmd_col_grip", *c)), Sense::click_and_drag());
                    let lit = h.hovered() || h.dragged();
                    if lit {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    }
                    ui.painter().vline(
                        x,
                        r.rect.y_range(),
                        egui::Stroke::new(1.0, if lit { ACCENT } else { MUTED.gamma_multiply(0.35) }),
                    );
                    if h.double_clicked() {
                        v.col_w[*c] = COL_W[*c];
                        v.col_drag = None;
                    } else if h.drag_started() {
                        // Columns keep their widths from here on, so only the
                        // dragged edge moves (Name stops filling the space).
                        if v.col_w[COL_NAME] == 0.0 {
                            v.col_w[COL_NAME] = name_w;
                        }
                        v.col_drag = Some((*c, width));
                    } else if h.dragged()
                        && let Some((dc, start)) = v.col_drag
                        && dc == *c
                        && let (Some(from), Some(at)) =
                            ui.input(|i| (i.pointer.press_origin(), i.pointer.interact_pos()))
                    {
                        let min = if *c == COL_NAME { 80.0 } else { 30.0 };
                        v.col_w[*c] = (start + at.x - from.x).max(min).round();
                    } else if h.drag_stopped() {
                        v.col_drag = None;
                    }
                }
            });
            ui.separator();
            if rows.is_empty() {
                ui.add_space(12.0);
                ui.label(RichText::new("Nothing to show here.").color(MUTED));
            }
            let cov = v.cov.as_ref().map(|c| &c.1);
            let mut clicked: Option<(String, egui::Modifiers)> = None;
            let mut menu_on: Option<String> = None;
            let step = row_h + ui.spacing().item_spacing.y;
            let mut area = egui::ScrollArea::vertical()
                .id_salt("cmd_list_rows")
                .auto_shrink([false, false]);
            // A newly opened folder starts at the top, not where the last one was.
            if std::mem::take(&mut v.list_top) {
                v.list_off = 0.0;
                area = area.vertical_scroll_offset(0.0);
            }
            if let Some(p) = v.scroll_to.take()
                && let Some(i) = rows.iter().position(|r| same(&r.e.full, &p))
            {
                // Only scroll when the row is out of view.
                let (top, bottom) = (i as f32 * step, (i + 1) as f32 * step);
                let shown = v.page.max(1) as f32 * step;
                if top < v.list_off {
                    area = area.vertical_scroll_offset(top);
                } else if bottom > v.list_off + shown {
                    area = area.vertical_scroll_offset(bottom - shown);
                }
            }
            let out = area.show_rows(ui, row_h, rows.len(), |ui, range| {
                    for r in &rows[range] {
                        let sel = v.is_selected(&r.e.full);
                        let resp = ui
                            .horizontal(|ui| {
                                ui.set_height(row_h);
                                let rect = ui.max_rect();
                                let band = egui::Rect::from_min_size(rect.min, egui::vec2(fixed + name_w, row_h));
                                let out = r.look.status == Status::Excluded;
                                if sel {
                                    ui.painter().rect_filled(band, 4, ACCENT_BG);
                                } else if out {
                                    ui.painter().add(hatch(band));
                                }
                                // Left out rows go faint, so what is backed up reads first.
                                let dim = |c: Color32| if out && !sel { c.gamma_multiply(0.55) } else { c };
                                ui.add_space(4.0);
                                rails(ui, app, &r.hits, row_h);
                                mark(ui, &r.look).on_hover_text(&r.look.word);
                                let drive = v.folder.is_none();
                                ui.label(
                                    RichText::new(if drive {
                                        icon::DRIVE
                                    } else if r.e.dir {
                                        icon::FOLDER
                                    } else {
                                        icon::FILE
                                    })
                                    .color(dim(if drive { ACCENT } else if r.e.dir { AMBER } else { MUTED })),
                                );
                                let mut name = RichText::new(&r.e.name);
                                if sel {
                                    name = name.color(Color32::WHITE);
                                } else if !matches!(r.look.status, Status::Backed | Status::Partly) {
                                    name = name.color(dim(MUTED));
                                }
                                if out {
                                    name = name.strikethrough();
                                }
                                let nr = cell(
                                    ui,
                                    name_w,
                                    row_h,
                                    egui::Label::new(name).truncate().sense(Sense::click()),
                                );
                                row_name_x.get_or_insert(nr.rect.left());
                                size_cell(ui, cw[COL_SIZE], row_h, r, folder_bytes, drive, &dim);
                                if v.show_dates {
                                    let m = if r.e.modified == 0 { String::new() } else { time::format(r.e.modified) };
                                    cell(ui, cw[COL_MODIFIED], row_h, egui::Label::new(RichText::new(m).color(dim(MUTED))).truncate());
                                }
                                cell(
                                    ui,
                                    cw[COL_STATUS],
                                    row_h,
                                    egui::Label::new(RichText::new(&r.look.word).size(11.5).color(dim(r.look.color)))
                                        .truncate(),
                                );
                                cell_ui(ui, cw[COL_JOBS], row_h, |ui| job_chips(ui, app, &r.hits, &r.e.full));
                                let last = r.look.last.map(|t| time::ago(t, now)).unwrap_or_default();
                                cell(ui, cw[COL_LAST], row_h, egui::Label::new(RichText::new(last).size(11.5).color(MUTED)).truncate());
                                let dests: Vec<String> = r
                                    .look
                                    .jobs
                                    .iter()
                                    .map(|&i| {
                                        let j = &app.cfg.jobs[i];
                                        if j.kind == Kind::Partition {
                                            j.backup_file().display().to_string()
                                        } else {
                                            j.destination.clone()
                                        }
                                    })
                                    .collect();
                                cell(
                                    ui,
                                    cw[COL_DEST],
                                    row_h,
                                    egui::Label::new(RichText::new(dests.join(", ")).size(11.5).color(MUTED))
                                        .truncate(),
                                );
                                nr
                            })
                            .inner;
                        if resp.clicked() {
                            clicked = Some((r.e.full.clone(), ui.input(|i| i.modifiers)));
                        }
                        if resp.double_clicked() {
                            if r.e.dir {
                                acts.push(Act::Navigate(Some(r.e.full.clone())));
                            } else {
                                acts.push(Act::Path(r.e.full.clone(), PathAct::Open));
                            }
                        }
                        if resp.secondary_clicked() {
                            menu_on = Some(r.e.full.clone());
                        }
                        if let Some(cov) = cov {
                            let targets = if sel && v.selected.len() > 1 {
                                v.selected.clone()
                            } else {
                                vec![r.e.full.clone()]
                            };
                            resp.context_menu(|ui| context_menu(ui, &app.cfg, cov, &targets, acts));
                        }
                    }
                });
            v.list_off = out.state.clamped_offset().y;
            v.page = ((out.inner_rect.height() / step).floor() as usize).max(1);
            if let (Some(h), Some(r)) = (head_name_x, row_name_x)
                && (r - h).abs() > 0.5
            {
                v.head_pad = (v.head_pad + r - h).max(0.0);
                ui.ctx().request_repaint();
            }
            if let Some((p, m)) = clicked {
                v.click(rows, &p, m);
            }
            // Right-clicking outside the selection selects that row.
            if let Some(p) = menu_on
                && !v.is_selected(&p)
            {
                v.selected = vec![p.clone()];
                v.anchor = Some(p);
            }
        });
}

fn info(v: &View, app: &App, rows: &[Row], ui: &mut egui::Ui, acts: &mut Vec<Act>, now: u64) {
    let Some(cov) = v.cov.as_ref().map(|c| &c.1) else { return };
    ui.add_space(4.0);
    if v.selected.len() > 1 {
        let picked: Vec<&Row> = rows.iter().filter(|r| v.is_selected(&r.e.full)).collect();
        style::title(ui, icon::LIST, &format!("{} items selected", v.selected.len()));
        let bytes: u64 = picked.iter().filter(|r| !r.e.dir).map(|r| r.e.size).sum();
        let count = |s: &[Status]| picked.iter().filter(|r| s.contains(&r.look.status)).count();
        ui.label(format!("{} in files", human_bytes(bytes)));
        ui.label(RichText::new(format!("{} backed up", count(&[Status::Backed]))).color(GREEN));
        ui.label(RichText::new(format!("{} partly backed up", count(&[Status::Partly]))).color(ACCENT));
        ui.label(
            RichText::new(format!(
                "{} not backed up or excluded",
                count(&[Status::None, Status::Off, Status::Excluded])
            ))
            .color(MUTED),
        );
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            if style::primary(ui, !app.busy(), icon::PLAY, "Back up now").clicked() {
                acts.push(Act::BackUp(v.selected.clone()));
            }
            if style::button(ui, icon::ADD, "New job from these").clicked() {
                acts.push(Act::NewJob(v.selected.clone()));
            }
        });
        return;
    }
    // One item: the selection, else the open folder.
    let entry = match v.selected.first() {
        Some(p) => rows.iter().find(|r| same(&r.e.full, p)).map(|r| r.e.clone()),
        None => v.folder.as_ref().map(|f| Entry {
            name: name_of(f),
            full: f.clone(),
            dir: true,
            size: 0,
            modified: 0,
            created: 0,
            accessed: 0,
            attrs: 0,
        }),
    };
    let Some(e) = entry else {
        style::title(ui, icon::DRIVE, "This PC");
        ui.add_space(8.0);
        jobs_summary(app, ui, acts, now);
        return;
    };
    let hits = cov.hits(&e.full, e.dir, e.size);
    let l = rows
        .iter()
        .find(|r| same(&r.e.full, &e.full))
        .map(|r| r.look.clone())
        .unwrap_or_else(|| look(&app.cfg, &app.state, cov, &hits, &e, now));
    ui.horizontal(|ui| {
        ui.label(RichText::new(if e.dir { icon::FOLDER } else { icon::FILE }).size(17.0).color(AMBER));
        ui.add(egui::Label::new(RichText::new(&e.name).family(style::semibold()).size(14.5)).truncate());
    });
    ui.add(egui::Label::new(RichText::new(&e.full).size(11.5).color(MUTED)).wrap());
    if !e.dir {
        ui.label(
            RichText::new(format!("{}, modified {}", human_bytes(e.size), time::format(e.modified)))
                .size(11.5)
                .color(MUTED),
        );
    } else {
        ui.horizontal_wrapped(|ui| {
            match sizes::get(&e.full) {
                Some(s) => {
                    ui.label(RichText::new(human_bytes(s.bytes)).family(style::semibold()).color(sizes::color(s.bytes)));
                    ui.label(RichText::new(sizes::detail(&s)).size(11.5).color(MUTED));
                }
                None => {
                    ui.label(RichText::new("Size not scanned").size(11.5).color(MUTED));
                }
            }
            let again = sizes::get(&e.full).is_some();
            if ui
                .small_button(style::label(icon::RULER, if again { "Scan again" } else { "Scan size" }))
                .on_hover_text("Total this folder and every folder in it")
                .clicked()
            {
                acts.push(Act::Path(e.full.clone(), PathAct::Sizes));
            }
        });
    }
    ui.add_space(6.0);
    egui::Frame::new()
        .fill(l.color.gamma_multiply(0.15))
        .stroke(egui::Stroke::new(1.0, l.color.gamma_multiply(0.6)))
        .corner_radius(8)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                mark(ui, &l);
                ui.label(RichText::new(&l.word).family(style::semibold()).color(l.color));
            });
            if let Some(t) = l.last {
                ui.label(
                    RichText::new(format!("Last backed up {} ({})", time::ago(t, now), time::format(t)))
                        .size(11.5),
                );
            }
            if let Some(f) = &l.changed {
                let short = f.strip_prefix(e.full.as_str()).unwrap_or(f).trim_start_matches('\\');
                ui.add(
                    egui::Label::new(RichText::new(format!("Changed: {short}")).size(11.5))
                        .wrap(),
                );
            }
        });
    ui.add_space(6.0);
    let paths = vec![e.full.clone()];
    ui.horizontal_wrapped(|ui| {
        let can = !app.busy() && !l.jobs.is_empty();
        if style::primary(ui, can, icon::PLAY, "Back up now").clicked() {
            acts.push(Act::BackUp(paths.clone()));
        }
        if style::button(ui, icon::ADD, "New job").clicked() {
            acts.push(Act::NewJob(paths.clone()));
        }
    });
    ui.add_space(8.0);
    if hits.is_empty() {
        ui.label(RichText::new("Not in any job").color(MUTED));
        let addable: Vec<&Job> = app.cfg.jobs.iter().filter(|j| !j.kind.one_source()).collect();
        if !addable.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Add it to:").color(MUTED));
                for j in addable {
                    if ui.button(&j.name).clicked() {
                        acts.push(Act::AddTo(j.name.clone(), paths.clone()));
                    }
                }
            });
        }
        return;
    }
    style::title(ui, icon::LIBRARY, "Jobs");
    for h in &hits {
        let j = &app.cfg.jobs[h.job];
        if j.kind == Kind::Partition {
            partition_card(app, ui, j, now, acts, Some((h, &paths)));
            ui.add_space(6.0);
            continue;
        }
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            let copy = coverage::copy_of(j, &h.source, &e.full);
            ui.horizontal_wrapped(|ui| {
                let (hc, ht) = job_health(j, &app.state, now);
                style::dot(ui, hc, 5.0);
                job_name(ui, app, j);
                ui.label(RichText::new(h.cover.word()).size(11.5).color(cover_color(h.cover)));
                ui.label(RichText::new(ht).size(11.5).color(hc));
            });
            ui.horizontal_wrapped(|ui| {
                if h.cover.backs_up()
                    && ui.add_enabled(!app.busy() && j.enabled, egui::Button::new(style::label(icon::PLAY, "Run"))).clicked()
                {
                    acts.push(Act::RunJob(j.name.clone()));
                }
                if ui.button(style::label(icon::EDIT, "Edit")).clicked() {
                    acts.push(Act::EditJob(j.name.clone()));
                }
                match &copy {
                    Some(c) => {
                        if ui.button(style::label(icon::OPEN_FOLDER, "Open copy")).clicked() {
                            acts.push(Act::OpenCopy(c.to_string_lossy().into_owned()));
                        }
                    }
                    None if (j.kind.uses_repo() || j.kind == Kind::Folders || j.kind == Kind::Partition)
                        && ui.button(style::label(icon::HISTORY, "Restore")).clicked() =>
                    {
                        acts.push(Act::Restore(j.name.clone()));
                    }
                    None => {}
                }
                exclude_buttons(ui, j, h, &paths, acts);
            });
        });
        ui.add_space(6.0);
    }
}

/// On "This PC": the partition backups in full, then every other job in
/// one line each.
fn jobs_summary(app: &App, ui: &mut egui::Ui, acts: &mut Vec<Act>, now: u64) {
    let parts: Vec<&Job> = app.cfg.jobs.iter().filter(|j| j.kind == Kind::Partition).collect();
    if !parts.is_empty() {
        style::title(ui, icon::DISC, "Partition backups");
        for j in parts {
            partition_card(app, ui, j, now, acts, None);
            ui.add_space(6.0);
        }
        ui.add_space(6.0);
    }
    let others: Vec<&Job> = app.cfg.jobs.iter().filter(|j| j.kind != Kind::Partition).collect();
    if app.cfg.jobs.is_empty() || !others.is_empty() {
        style::title(ui, icon::LIBRARY, "Jobs");
    }
    if app.cfg.jobs.is_empty() {
        ui.label(RichText::new("No jobs").color(MUTED));
    }
    for j in others {
        let (c, t) = job_health(j, &app.state, now);
        ui.horizontal_wrapped(|ui| {
            style::dot(ui, c, 5.0);
            job_name(ui, app, j);
            ui.label(RichText::new(t).size(11.5).color(c));
        });
        ui.label(
            RichText::new(format!("{}  \u{2192}  {}", j.sources.join(", "), j.destination))
                .size(11.0)
                .color(MUTED),
        );
        ui.add_space(4.0);
    }
}

/// Look at the partition jobs' backup files (each on its own thread, see
/// [`backups::View::read`]) when never looked at, looked at a while ago, or
/// looked at before the job's last run.
fn read_partitions(app: &App, ctx: &egui::Context) {
    let parts: Vec<Job> = app.cfg.jobs.iter().filter(|j| j.kind == Kind::Partition).cloned().collect();
    if parts.is_empty() {
        return;
    }
    let stale = app.backups.stale(&parts);
    for j in &parts {
        let ran_since = !app.backups.reading(&j.name)
            && app
                .state
                .last
                .get(&j.name)
                .is_some_and(|r| app.backups.look(&j.name).is_some_and(|l| l.at < r.finished));
        if ran_since || stale.iter().any(|s| s.name == j.name) {
            app.backups.read(ctx, j);
        }
    }
    ctx.request_repaint_after(Duration::from_secs(5));
}

/// Whole-disk partition jobs: the drive roots in their newest backup.
pub fn disk_mounts(app: &App) -> HashMap<String, Vec<String>> {
    app.cfg
        .jobs
        .iter()
        .filter(|j| {
            j.kind == Kind::Partition
                && j.sources.iter().any(|s| btu_scan::partitions::parse_disk_source(s).is_some())
        })
        .filter_map(|j| {
            let l = app.backups.look(&j.name)?;
            Some((j.name.clone(), l.items.last()?.mounts.clone()))
        })
        .collect()
}

/// A partition source as shown: `C:\`, or the disk a whole-disk job takes.
fn partition_name(s: &str) -> String {
    match btu_scan::partitions::parse_disk_source(s) {
        Some(id) => format!("Disk {id}"),
        None => s.to_string(),
    }
}

/// One partition job: its backup file, the full and incremental backups in
/// it, what the next one will be and when, and the last check.
fn partition_card(
    app: &App,
    ui: &mut egui::Ui,
    j: &Job,
    now: u64,
    acts: &mut Vec<Act>,
    item: Option<(&Hit, &Vec<String>)>,
) {
    use btu_jobs::dest::{Item, ItemKind};
    let look = app.backups.look(&j.name);
    let reading = app.backups.reading(&j.name);
    let checks = app.state.checks_of(&j.name);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            let (hc, ht) = job_health(j, &app.state, now);
            style::dot(ui, hc, 5.0);
            job_name(ui, app, j);
            if let Some((h, _)) = item {
                ui.label(RichText::new(h.cover.word()).size(11.5).color(cover_color(h.cover)));
            }
            ui.label(RichText::new(ht).size(11.5).color(hc));
        });
        let items: Vec<&Item> = look
            .as_ref()
            .map(|l| {
                l.items
                    .iter()
                    .filter(|i| matches!(i.kind, ItemKind::Full | ItemKind::Incremental))
                    .collect()
            })
            .unwrap_or_default();
        let key = |t: &str| RichText::new(t).size(11.5).color(MUTED);
        let val = |t: String| RichText::new(t).size(11.5);
        egui::Grid::new(("cmd_part", &j.name))
            .num_columns(2)
            .spacing([10.0, 3.0])
            .show(ui, |ui| {
                ui.label(key("Partition"));
                let mut what = j.sources.iter().map(|s| partition_name(s)).collect::<Vec<_>>().join(", ");
                let mounts = items.last().map(|i| &i.mounts).filter(|m| !m.is_empty());
                if let Some(m) = mounts.filter(|_| j.sources.iter().any(|s| btu_scan::partitions::parse_disk_source(s).is_some())) {
                    what = format!("{what}  ·  {}", m.join(", "));
                }
                ui.add(egui::Label::new(val(what)).wrap());
                ui.end_row();

                ui.label(key(if j.split_files { "Backup files" } else { "Backup file" }));
                let size = look
                    .as_ref()
                    .and_then(|l| l.stored.or_else(|| l.files.first().filter(|f| f.exists).and_then(|f| f.bytes)))
                    .map(|b| format!("  ·  {}", human_bytes(b)))
                    .unwrap_or_default();
                let file = j.backup_file();
                let shown = if j.split_files {
                    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    let pieces = if j.piece_mb > 0 { format!(", in pieces of {} MB", j.piece_mb) } else { String::new() };
                    format!(
                        "{}  (one per backup{pieces})",
                        file.with_file_name(format!("{stem}-*.btu")).display()
                    )
                } else {
                    file.display().to_string()
                };
                ui.add(egui::Label::new(val(format!("{shown}{size}"))).wrap());
                ui.end_row();

                match &look {
                    Some(l) => {
                        if let Some((free, total)) = l.space {
                            ui.label(key("Free"));
                            ui.label(val(format!("{} of {}", human_bytes(free), human_bytes(total))));
                            ui.end_row();
                        }
                        if let Some(p) = &l.problem {
                            ui.label(key("Destination"));
                            let c = if l.reachable { AMBER } else { RED };
                            ui.add(egui::Label::new(RichText::new(p).size(11.5).color(c)).wrap());
                            ui.end_row();
                        }
                    }
                    None if reading => {
                        ui.label(key("Destination"));
                        ui.label(key("Reading"));
                        ui.end_row();
                    }
                    None => {}
                }

                if look.is_some() {
                    let fulls = items.iter().filter(|i| i.kind == ItemKind::Full).count();
                    ui.label(key("Backups"));
                    ui.label(val(format!(
                        "{}  ·  {fulls} full  ·  {} incremental",
                        items.len(),
                        items.len() - fulls
                    )));
                    ui.end_row();
                }
                let line = |i: &Item, bytes: Option<u64>| {
                    let b = bytes.map(|b| format!("  ·  {}", human_bytes(b))).unwrap_or_default();
                    format!("#{}  {}  ·  {}{b}", i.id, time::format(i.time), time::ago(i.time, now))
                };
                if let Some(f) = items.iter().rev().find(|i| i.kind == ItemKind::Full) {
                    ui.label(key("Last full"));
                    ui.label(val(line(f, f.added.or(f.data))));
                    ui.end_row();
                }
                if let Some(i) = items.last().filter(|i| i.kind == ItemKind::Incremental) {
                    ui.label(key("Last incremental"));
                    ui.label(val(line(i, i.added)));
                    ui.end_row();
                }

                ui.label(key("Next"));
                let kinds: Vec<bool> = items.iter().map(|i| i.kind == ItemKind::Full).collect();
                let what = match &look {
                    None => "",
                    Some(_) if btu_jobs::runner::full_due_after(j, &kinds) => "Full",
                    Some(_) => "Incremental",
                };
                let when = match btu_jobs::runner::next_run(j, &app.state, now) {
                    _ if !j.enabled => "Off".to_string(),
                    Some(t) if t <= now => "Due now".into(),
                    Some(t) => format!("{}  ·  in {}", time::format(t), until(t - now)),
                    None => "Manual".into(),
                };
                let mut next: Vec<String> = [what.to_string(), when].into_iter().filter(|s| !s.is_empty()).collect();
                if j.full_every > 0 {
                    next.push(format!("full every {}", j.full_every));
                }
                ui.label(val(next.join("  ·  ")));
                ui.end_row();

                ui.label(key("Check"));
                let (cc, ct) = backups::health(look.as_ref(), &checks, reading);
                ui.label(RichText::new(ct).size(11.5).color(cc));
                ui.end_row();
            });
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!app.busy() && j.enabled, egui::Button::new(style::label(icon::PLAY, "Run")))
                .clicked()
            {
                acts.push(Act::RunJob(j.name.clone()));
            }
            if ui.button(style::label(icon::EDIT, "Edit")).clicked() {
                acts.push(Act::EditJob(j.name.clone()));
            }
            if ui
                .add_enabled(!items.is_empty(), egui::Button::new(style::label(icon::HISTORY, "Restore")))
                .clicked()
            {
                acts.push(Act::Restore(j.name.clone()));
            }
            if ui.button(style::label(icon::DRIVE, "Destination")).clicked() {
                acts.push(Act::ShowDest(j.name.clone()));
            }
            if let Some((h, paths)) = item {
                exclude_buttons(ui, j, h, paths, acts);
            }
        });
    });
}

/// `secs` from now, roughly: "5 min", "3 h", "2 days".
fn until(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{} min", s.div_ceil(60).max(1)),
        s if s < 2 * 86400 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86400),
    }
}

/// Change one job's ticked folders and save the job file.
fn edit_sel(app: &mut App, name: &str, f: impl FnOnce(&mut Selection, Kind) -> Result<(), String>) -> Result<(), String> {
    let mut cfg = app.cfg.clone();
    let j = cfg
        .jobs
        .iter_mut()
        .find(|j| j.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("no job called '{name}'"))?;
    let part = j.kind == Kind::Partition;
    let mut sel = if part {
        Selection::new(&coverage::partition_roots(j, &disk_mounts(app)), &j.skip)
    } else {
        j.selection()
    };
    let roots = sel.sources.clone();
    f(&mut sel, j.kind)?;
    if !j.kind.one_source() {
        sel.fold(&files::children);
    }
    if part {
        // The partitions stay; only what is left out inside them changes.
        if sel.sources.len() != roots.len() {
            return Err(format!("'{name}' backs up whole partitions; leave out folders inside them"));
        }
    } else {
        j.sources = sel.sources.clone();
    }
    j.skip = sel
        .skip
        .iter()
        .filter(|k| sel.sources.iter().any(|s| within(k, s)))
        .cloned()
        .collect();
    j.validate()?;
    let saved = j.name.clone();
    app.store.save(&cfg)?;
    app.cfg = cfg;
    // An editor showing this job, untouched, would save the old folders back.
    if app
        .editor
        .as_ref()
        .is_some_and(|ed| ed.original_name() == Some(saved.as_str()) && !ed.dirty())
    {
        app.editor = None;
    }
    Ok(())
}

/// Carry out an action. Also used by the control API.
pub fn apply(app: &mut App, ctx: &egui::Context, a: Act) -> Result<String, String> {
    match a {
        Act::Navigate(to) => {
            if let Some(p) = &to
                && !btu_shell::disk_path(p).is_dir()
                && !btu_jobs::vdisk::is_virtual(p)
            {
                return Err(format!("{p} is not a folder"));
            }
            app.commander.navigate(to);
            Ok(String::new())
        }
        Act::BackUp(paths) => {
            if app.busy() {
                return Err("something is already running".into());
            }
            let cov = Coverage::with_mounts(&app.cfg, &disk_mounts(app));
            let mut idx: Vec<usize> = paths
                .iter()
                .flat_map(|p| cov.hits(p, btu_shell::disk_path(p).is_dir(), 0))
                .filter(|h| cov.enabled(h.job) && h.cover.backs_up())
                .map(|h| h.job)
                .collect();
            idx.sort();
            idx.dedup();
            if idx.is_empty() {
                return Err("No job backs this up yet. Right-click it and make a new job, or add it to one.".into());
            }
            let jobs: Vec<Job> = idx.iter().map(|&i| app.cfg.jobs[i].clone()).collect();
            let names: Vec<String> = jobs.iter().map(|j| j.name.clone()).collect();
            app.run_jobs(ctx, jobs);
            Ok(format!("running {}", names.join(", ")))
        }
        Act::RunJob(name) => menu::apply(app, ctx, menu::Request::Job(name, menu::JobAct::Run)),
        Act::EditJob(name) => menu::apply(app, ctx, menu::Request::Job(name, menu::JobAct::Edit)),
        Act::NewJob(paths) => {
            if paths.is_empty() {
                return Err("pick some folders or files first".into());
            }
            editor::open_new_with(app, &paths)
        }
        Act::AddTo(name, paths) => {
            edit_sel(app, &name, |sel, kind| {
                if kind.one_source() {
                    return Err(format!(
                        "'{name}' backs up exactly one folder; make a new job for this instead"
                    ));
                }
                for p in &paths {
                    sel.set(p, true, &files::children);
                }
                Ok(())
            })?;
            Ok(format!("added {} to '{name}'", short_list(&paths)))
        }
        Act::Exclude(name, paths) => {
            edit_sel(app, &name, |sel, _| {
                for p in &paths {
                    if sel.source_of(p).is_none() {
                        return Err(format!("{p} isn't inside a folder '{name}' backs up"));
                    }
                    sel.set(p, false, &files::children);
                }
                if sel.sources.is_empty() {
                    return Err(format!(
                        "that is everything '{name}' backs up; switch the job off or delete it instead"
                    ));
                }
                Ok(())
            })?;
            Ok(format!("'{name}' leaves out {} now", short_list(&paths)))
        }
        Act::Include(name, paths) => {
            edit_sel(app, &name, |sel, _| {
                for p in &paths {
                    if sel.source_of(p).is_none() {
                        return Err(format!("{p} isn't inside a folder '{name}' backs up"));
                    }
                    sel.set(p, true, &files::children);
                }
                Ok(())
            })?;
            Ok(format!("'{name}' backs up {} again", short_list(&paths)))
        }
        Act::Restore(name) => {
            let j = app
                .cfg
                .jobs
                .iter()
                .find(|j| j.name.eq_ignore_ascii_case(&name))
                .ok_or_else(|| format!("no job called '{name}'"))?
                .clone();
            app.tab = Tab::Restore;
            if j.kind == Kind::Partition {
                app.restore.show_archive(&j.backup_file())?;
            } else if j.kind.uses_repo() {
                app.restore.repo = j.destination.clone();
                if !app.busy() {
                    restore::load(app, ctx);
                }
            }
            Ok(format!("restore from '{}'", j.name))
        }
        Act::ShowDest(name) => {
            let j = app
                .cfg
                .jobs
                .iter()
                .find(|j| j.name.eq_ignore_ascii_case(&name))
                .ok_or_else(|| format!("no job called '{name}'"))?;
            app.backups.selected = Some(j.name.clone());
            app.backups.picked.clear();
            app.backups.confirm = false;
            app.tab = Tab::Destinations;
            Ok(String::new())
        }
        Act::OpenCopy(p) => menu::apply(app, ctx, menu::Request::Path(p, PathAct::Reveal)),
        Act::Path(p, act) => menu::apply(app, ctx, menu::Request::Path(p, act)),
    }
}

/// For the control API: a key press, as if typed in the list.
pub fn press(app: &mut App, ctx: &egui::Context, n: Nav, shift: bool) -> Result<Value, String> {
    app.commander.mounts = disk_mounts(app);
    let (rows, _) = app.commander.rows(&app.cfg, &app.state, ctx);
    let msg = match app.commander.nav(&rows, n, shift) {
        Some(a) => apply(app, ctx, a)?,
        None => String::new(),
    };
    Ok(json!({
        "folder": app.commander.folder,
        "selected": app.commander.selected,
        "cursor": app.commander.cursor,
        "message": msg,
    }))
}

fn short_list(paths: &[String]) -> String {
    match paths {
        [one] => one.clone(),
        _ => format!("{} items", paths.len()),
    }
}

/// For the control API: the open folder's rows.
pub fn rows_json(app: &mut App, ctx: &egui::Context) -> Value {
    app.commander.mounts = disk_mounts(app);
    let (rows, err) = app.commander.rows(&app.cfg, &app.state, ctx);
    json!({
        "folder": app.commander.folder,
        "error": err,
        "selected": app.commander.selected,
        "rows": rows.iter().map(|r| json!({
            "name": r.e.name,
            "path": r.e.full,
            "dir": r.e.dir,
            "bytes": r.bytes,
            "status": format!("{:?}", r.look.status),
            "word": r.look.word,
            "changed": r.look.changed,
            "attention": r.look.attention,
            "last": r.look.last,
            "jobs": r.look.jobs.iter().map(|&i| app.cfg.jobs[i].name.clone()).collect::<Vec<_>>(),
            "hits": r.hits.iter().map(|h| json!({
                "job": app.cfg.jobs[h.job].name,
                "cover": format!("{:?}", h.cover),
                "source": h.source,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// For the control API: an action by its words.
pub fn parse_act(body: &Value) -> Result<Act, String> {
    let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
    let paths: Vec<String> = match body.get("paths") {
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        Some(Value::String(p)) => p.split('|').map(str::to_string).collect(),
        _ => s("path").into_iter().collect(),
    };
    let job = || s("job").ok_or_else(|| "'job' is required".to_string());
    Ok(match s("action").as_deref().unwrap_or("") {
        "backup" => Act::BackUp(paths),
        "new_job" => Act::NewJob(paths),
        "add_to" => Act::AddTo(job()?, paths),
        "exclude" => Act::Exclude(job()?, paths),
        "include" => Act::Include(job()?, paths),
        "run" => Act::RunJob(job()?),
        "edit" => Act::EditJob(job()?),
        "restore" => Act::Restore(job()?),
        "destination" => Act::ShowDest(job()?),
        a => {
            return Err(format!(
                "no commander action '{a}'; use backup, new_job, add_to, exclude, include, run, edit, restore or destination"
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use btu_jobs::RunRecord;

    fn cfg_with(kind: &str) -> Config {
        serde_json::from_value(json!({
            "jobs": [{ "name": "docs", "kind": kind, "sources": ["C:\\Docs"], "destination": "E:\\b" }]
        }))
        .unwrap()
    }

    fn entry(p: &str, dir: bool, modified: u64) -> Entry {
        Entry {
            name: name_of(p),
            full: p.into(),
            dir,
            size: 1,
            modified,
            created: 0,
            accessed: 0,
            attrs: 0,
        }
    }

    fn rec(started: u64, finished: u64, ok: bool) -> RunRecord {
        RunRecord {
            started,
            finished,
            ok,
            ..Default::default()
        }
    }

    #[test]
    fn looks_follow_the_run_history() {
        let cfg = cfg_with("mirror");
        let cov = Coverage::new(&cfg);
        let mut st = State::default();
        let now = 10_000;
        let e = entry("C:\\Docs\\a.txt", false, 500);
        let hits = cov.hits(&e.full, false, 1);

        let l = look(&cfg, &st, &cov, &hits, &e, now);
        assert!(l.attention && l.word.contains("never ran"), "{l:?}");

        st.last_ok.insert("docs".into(), rec(1000, 1100, true));
        st.last.insert("docs".into(), rec(1000, 1100, true));
        let l = look(&cfg, &st, &cov, &hits, &e, now);
        assert_eq!((l.color, l.word.as_str(), l.last), (GREEN, "Backed up", Some(1100)));

        // Written after the run started.
        let e2 = entry("C:\\Docs\\a.txt", false, 1050);
        assert_eq!(look(&cfg, &st, &cov, &hits, &e2, now).word, "Changed since last backup");

        st.last.insert("docs".into(), rec(2000, 2100, false));
        let l = look(&cfg, &st, &cov, &hits, &e, now);
        assert_eq!(l.color, RED);
        assert!(l.attention);

        // A run that only took another folder says nothing about this one.
        let mut r = rec(1000, 1100, true);
        r.sources = vec!["C:\\Other".into()];
        st.last_ok.insert("docs".into(), r.clone());
        st.last.insert("docs".into(), r);
        let l = look(&cfg, &st, &cov, &hits, &e, now);
        assert!(l.word.contains("added after"), "{l:?}");
        assert_eq!(l.last, None);

        let out = entry("D:\\x.txt", false, 1);
        let l = look(&cfg, &st, &cov, &[], &out, now);
        assert_eq!((l.status, l.word.as_str()), (Status::None, "Not backed up"));
    }

    #[test]
    fn the_keyboard_moves_like_explorer() {
        let row = |p: &str, dir: bool| Row {
            e: entry(p, dir, 0),
            hits: Vec::new(),
            look: Look {
                status: Status::None,
                color: MUTED,
                word: String::new(),
                attention: false,
                last: None,
                jobs: Vec::new(),
                since: None,
                changed: None,
            },
            bytes: None,
        };
        let rows = vec![row("C:\\T\\a", true), row("C:\\T\\b", true), row("C:\\T\\c.txt", false)];
        let mut v = View { folder: Some("C:\\T".into()), page: 2, ..View::default() };

        assert_eq!(v.nav(&rows, Nav::Down, false), None);
        assert_eq!(v.selected, ["C:\\T\\a"]);
        v.nav(&rows, Nav::Down, true);
        v.nav(&rows, Nav::Down, true);
        assert_eq!(v.selected, ["C:\\T\\a", "C:\\T\\b", "C:\\T\\c.txt"]);
        v.nav(&rows, Nav::Down, false);
        assert_eq!(v.selected, ["C:\\T\\c.txt"], "stops at the end");
        assert_eq!(v.nav(&rows, Nav::Open, false), Some(Act::Path("C:\\T\\c.txt".into(), PathAct::Open)));
        v.nav(&rows, Nav::Home, false);
        assert_eq!(v.nav(&rows, Nav::Open, false), Some(Act::Navigate(Some("C:\\T\\a".into()))));
        v.nav(&rows, Nav::PageDown, false);
        assert_eq!(v.cursor.as_deref(), Some("C:\\T\\c.txt"));
        v.nav(&rows, Nav::All, false);
        assert_eq!(v.selected.len(), 3);
        v.nav(&rows, Nav::Clear, false);
        assert!(v.selected.is_empty());
        assert_eq!(v.nav(&rows, Nav::Parent, false), Some(Act::Navigate(Some("C:\\".into()))));

        // Going up selects the folder we came out of; back returns.
        v.navigate(Some("C:\\T\\a".into()));
        v.navigate(Some("C:\\T".into()));
        assert_eq!(v.selected, ["C:\\T\\a"]);
        assert!(v.go_back());
        assert_eq!(v.folder.as_deref(), Some("C:\\T\\a"));

        let mut pc = View::default();
        assert_eq!(pc.nav(&rows, Nav::Parent, false), None, "nothing above This PC");
    }

    #[test]
    fn a_folder_with_a_newer_file_inside_is_found() {
        let d = std::env::temp_dir().join(format!("btu-cmd-newer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("deep").join("er")).unwrap();
        std::fs::create_dir_all(d.join("skipped")).unwrap();
        std::fs::write(d.join("deep").join("er").join("new.txt"), "x").unwrap();
        std::fs::write(d.join("skipped").join("new.txt"), "x").unwrap();
        let root = norm(&d.to_string_lossy());
        let cfg: Config = serde_json::from_value(json!({
            "jobs": [{ "name": "t", "kind": "mirror", "sources": [root], "destination": "E:\\b",
                       "exclude": ["skipped"] }]
        }))
        .unwrap();
        let cov = Coverage::new(&cfg);
        let deep = norm(&d.join("deep").to_string_lossy());
        match find_newer(&cov, 0, &deep, 0) {
            Found::Newer(f) => assert!(f.ends_with("new.txt"), "{f}"),
            f => panic!("{f:?}"),
        }
        // Nothing written after "now + an hour".
        assert_eq!(find_newer(&cov, 0, &deep, now_secs() + 3600), Found::Clean);
        // Left out by a rule: not looked at.
        let skipped = norm(&d.join("skipped").to_string_lossy());
        assert_eq!(find_newer(&cov, 0, &skipped, 0), Found::Clean);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn api_actions_parse() {
        assert_eq!(
            parse_act(&json!({"action": "add_to", "job": "docs", "paths": ["C:\\a", "C:\\b"]})).unwrap(),
            Act::AddTo("docs".into(), vec!["C:\\a".into(), "C:\\b".into()])
        );
        assert_eq!(
            parse_act(&json!({"action": "backup", "path": "C:\\a"})).unwrap(),
            Act::BackUp(vec!["C:\\a".into()])
        );
        assert!(parse_act(&json!({"action": "exclude", "path": "C:\\a"})).is_err());
        assert!(parse_act(&json!({"action": "nuke"})).is_err());
    }
}

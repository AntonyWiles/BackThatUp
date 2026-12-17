//! The folder view: a details list like Explorer's (and Files'), with the
//! command bar above it and the status bar below.
//!
//! Folders are read on a worker thread and watched for changes. Copy, move,
//! delete and rename go through the Windows shell (`btu_shell::fileop`), so
//! they show Explorer's own progress and conflict dialogs, use the recycle
//! bin and can be undone in Explorer. The clipboard is Explorer's too.

use std::cmp::Ordering as Cmp;
use std::collections::HashSet;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use btu_scan::human_bytes;
use btu_shell::fileop::{self, Op, Outcome};
use egui::{self, Key, Rect, RichText, Sense, Stroke, vec2};

use super::menu::{self, PathAct};
use super::style::{self, ACCENT, ACCENT_BG, BORDER, HOVER, MUTED, SURFACE, TEXT, icon};
use super::{App, Tab, chrome, tags};
use crate::history::{Entry as HistEntry, Kind as HistKind};

const ICON: f32 = 16.0;

const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;
const ATTR_DIR: u32 = 0x10;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub modified: u64,
    /// Unix seconds.
    pub created: u64,
    pub hidden: bool,
    /// Lower-case path: selection uses it (a tag's list can hold two
    /// items of the same name).
    key: String,
    /// Lower-case name: the filter and type-ahead use it.
    lname: String,
}

pub use crate::settings::{ExplorerPrefs as Prefs, FolderView, SortCol as Col, ViewMode, cols};

/// A column of the details view besides Name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Column {
    Modified,
    Created,
    Type,
    Size,
    Tags,
    Drive,
    Path,
}

impl Column {
    const ALL: [Column; 7] = [Column::Modified, Column::Created, Column::Type, Column::Size, Column::Tags, Column::Drive, Column::Path];

    fn bit(self) -> u8 {
        match self {
            Column::Modified => cols::MODIFIED,
            Column::Created => cols::CREATED,
            Column::Type => cols::TYPE,
            Column::Size => cols::SIZE,
            Column::Tags => cols::TAGS,
            Column::Drive => cols::DRIVE,
            Column::Path => cols::PATH,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Column::Modified => "Date modified",
            Column::Created => "Date created",
            Column::Type => "Type",
            Column::Size => "Size",
            Column::Tags => "Tags",
            Column::Drive => "Drive",
            Column::Path => "Full path",
        }
    }

    fn sort(self) -> Col {
        match self {
            Column::Modified => Col::Modified,
            Column::Created => Col::Created,
            Column::Type => Col::Type,
            Column::Size => Col::Size,
            Column::Tags => Col::Tags,
            Column::Drive => Col::Drive,
            Column::Path => Col::Path,
        }
    }

    fn width(self, v: &FolderView) -> u16 {
        match self {
            Column::Modified => v.col_w[1],
            Column::Created => v.created_w,
            Column::Type => v.col_w[2],
            Column::Size => v.col_w[3],
            Column::Tags => v.extra_w[0],
            Column::Drive => v.extra_w[1],
            Column::Path => v.extra_w[2],
        }
    }

    fn set_width(self, v: &mut FolderView, w: u16) {
        match self {
            Column::Modified => v.col_w[1] = w,
            Column::Created => v.created_w = w,
            Column::Type => v.col_w[2] = w,
            Column::Size => v.col_w[3] = w,
            Column::Tags => v.extra_w[0] = w,
            Column::Drive => v.extra_w[1] = w,
            Column::Path => v.extra_w[2] = w,
        }
    }

    fn default_width(self) -> u16 {
        Column::width(self, &FolderView::default())
    }
}

/// Ticks for the columns shown; true if one was ticked or unticked.
fn column_checks(ui: &mut egui::Ui, shown: &mut u8) -> bool {
    let mut changed = false;
    let mut name = true;
    ui.add_enabled(false, egui::Checkbox::new(&mut name, "Name"));
    for c in Column::ALL {
        let mut on = *shown & c.bit() != 0;
        if ui.checkbox(&mut on, c.label()).changed() {
            *shown ^= c.bit();
            changed = true;
        }
    }
    changed
}

/// `C:` is the current directory on C:; the drive itself is `C:\`.
pub fn norm_dir(d: &str) -> String {
    // Not `trim()`: a folder's name can end in a space ("Mazda ").
    let d = d.trim_start().trim_end_matches(['\r', '\n', '\t']).trim_matches('"');
    if d.len() == 2 && d.ends_with(':') {
        format!("{d}\\")
    } else if d.len() > 3 {
        d.trim_end_matches('\\').to_string()
    } else {
        d.to_string()
    }
}

fn entry(path: String, name: String, md: &std::fs::Metadata) -> Entry {
    use std::os::windows::fs::MetadataExt;
    let attrs = md.file_attributes();
    let ft = md.last_write_time();
    let ct = md.creation_time();
    Entry {
        key: path.to_lowercase(),
        lname: name.to_lowercase(),
        path,
        dir: attrs & ATTR_DIR != 0,
        size: md.file_size(),
        modified: (ft / 10_000_000).saturating_sub(11_644_473_600),
        created: (ct / 10_000_000).saturating_sub(11_644_473_600),
        hidden: attrs & (ATTR_HIDDEN | ATTR_SYSTEM) != 0,
        name,
    }
}

fn read(dir: &str) -> Result<Vec<Entry>, String> {
    let rd = std::fs::read_dir(btu_shell::disk_path(dir)).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        // On Windows this comes with the directory listing: no extra call.
        let Ok(md) = e.metadata() else { continue };
        let name = e.file_name().to_string_lossy().into_owned();
        // Built from `dir`, not `e.path()`, which carries `\\?\` when
        // the folder has an odd name.
        let path = Path::new(dir).join(&name).to_string_lossy().into_owned();
        out.push(entry(path, name, &md));
    }
    Ok(out)
}

/// A tag's items, from wherever they are. Those not there now (deleted,
/// or on a drive not plugged in) are left out.
fn read_tagged(paths: &[String]) -> Vec<Entry> {
    paths
        .iter()
        .filter_map(|p| {
            let md = std::fs::metadata(btu_shell::disk_path(p)).ok()?;
            let name = Path::new(p).file_name().map_or_else(|| p.clone(), |n| n.to_string_lossy().into_owned());
            Some(entry(p.clone(), name, &md))
        })
        .collect()
}

/// Explorer's order for names: digits compare as numbers, case is ignored.
pub fn natural(a: &str, b: &str) -> Cmp {
    if a.is_ascii() && b.is_ascii() {
        natural_ascii(a.as_bytes(), b.as_bytes())
    } else {
        natural_chars(a, b)
    }
}

/// `natural` for ASCII names, the same order without allocating: sorting
/// a search's few hundred thousand results spends most of its time here.
fn natural_ascii(a: &[u8], b: &[u8]) -> Cmp {
    let (mut i, mut j) = (0, 0);
    loop {
        match (a.get(i), b.get(j)) {
            (None, None) => return Cmp::Equal,
            (None, _) => return Cmp::Less,
            (_, None) => return Cmp::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let run = |s: &[u8], mut k: usize| {
                    while s.get(k).is_some_and(|&c| c == b'0') {
                        k += 1;
                    }
                    let from = k;
                    while s.get(k).is_some_and(u8::is_ascii_digit) {
                        k += 1;
                    }
                    (from, k)
                };
                let ((n0, n1), (m0, m1)) = (run(a, i), run(b, j));
                let o = (n1 - n0).cmp(&(m1 - m0)).then_with(|| a[n0..n1].cmp(&b[m0..m1]));
                if o != Cmp::Equal {
                    return o;
                }
                (i, j) = (n1, m1);
            }
            (Some(c), Some(d)) => {
                let o = c.to_ascii_lowercase().cmp(&d.to_ascii_lowercase());
                if o != Cmp::Equal {
                    return o;
                }
                i += 1;
                j += 1;
            }
        }
    }
}

fn natural_chars(a: &str, b: &str) -> Cmp {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Cmp::Equal,
            (None, _) => return Cmp::Less,
            (_, None) => return Cmp::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let mut n = String::new();
                while let Some(c) = x.peek().copied().filter(char::is_ascii_digit) {
                    n.push(c);
                    x.next();
                }
                let mut m = String::new();
                while let Some(d) = y.peek().copied().filter(char::is_ascii_digit) {
                    m.push(d);
                    y.next();
                }
                let (nt, mt) = (n.trim_start_matches('0'), m.trim_start_matches('0'));
                let o = nt.len().cmp(&mt.len()).then_with(|| nt.cmp(mt));
                if o != Cmp::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Cmp::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

struct Rename {
    path: String,
    text: String,
    started: bool,
}

type Loaded = (u64, String, Result<Vec<Entry>, String>);

/// A file looked up again: its key, and its size and date (none if gone).
type Stat = (String, Option<(u64, u64)>);

/// A file on screen to look at: key, path, and the size and date shown.
type PollFile = (String, String, u64, u64);

/// A file's size and date, by the file itself: the folder's listing lags
/// behind a file still open for writing.
fn stat(path: &str) -> Option<(u64, u64)> {
    use std::os::windows::fs::MetadataExt;
    let m = std::fs::metadata(btu_shell::disk_path(path)).ok()?;
    Some((m.file_size(), unix(m.last_write_time())))
}

/// A thread that looks at the files on screen every 1.5 s and wakes the
/// window only when one has changed, so nothing is drawn while nothing
/// changes. Stops when dropped.
struct Poller {
    /// Whether to look now, and the files on screen.
    want: std::sync::Arc<std::sync::Mutex<(bool, Vec<PollFile>)>>,
    found: std::sync::Arc<std::sync::Mutex<Vec<Stat>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Poller {
    fn new(ctx: &egui::Context) -> Poller {
        use std::sync::atomic::Ordering::Relaxed;
        let p = Poller { want: Default::default(), found: Default::default(), stop: Default::default() };
        let (want, found, stop, ctx) = (p.want.clone(), p.found.clone(), p.stop.clone(), ctx.clone());
        let _ = std::thread::Builder::new().name("poll-files".into()).spawn(move || {
            loop {
                for _ in 0..15 {
                    std::thread::sleep(Duration::from_millis(100));
                    if stop.load(Relaxed) {
                        return;
                    }
                }
                let (on, files) = want.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if !on {
                    continue;
                }
                let changed: Vec<Stat> = files
                    .into_iter()
                    .filter_map(|(k, path, size, modified)| {
                        let now = stat(&path)?;
                        (now != (size, modified)).then_some((k, Some(now)))
                    })
                    .collect();
                if !changed.is_empty() && !stop.load(Relaxed) {
                    found.lock().unwrap_or_else(|e| e.into_inner()).extend(changed);
                    ctx.request_repaint();
                }
            }
        });
        p
    }

    /// Say what to look at; take what was found changed.
    fn set(&self, on: bool, files: Vec<PollFile>) -> Vec<Stat> {
        *self.want.lock().unwrap_or_else(|e| e.into_inner()) = (on, files);
        std::mem::take(&mut *self.found.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A selection rectangle being dragged out over the list.
struct Marquee {
    /// Where it started: screen x, and y measured from the top of the rows.
    start: egui::Pos2,
    /// What was selected before (kept when Ctrl or Shift is held).
    base: HashSet<String>,
}

/// One tab's folder view.
pub struct View {
    pub dir: String,
    entries: Vec<Entry>,
    /// Indices into `entries`, sorted and filtered.
    order: Vec<usize>,
    error: Option<String>,
    loading: Option<Receiver<Loaded>>,
    generation: u64,
    watch: Option<btu_shell::watch::Watch>,
    /// What `watch` watches: under every subfolder too (for folder
    /// sizes), and which changes.
    watch_mode: (bool, u32),
    /// Watching was tried for this folder (and failed, if `watch` is none).
    watch_tried: bool,
    /// When a watched change was last applied (changes are batched).
    reread_at: Option<Instant>,
    /// Items were added, removed or renamed while the list wasn't to follow
    /// them (the window was behind others): read it when it may.
    owed_read: bool,
    /// Files written to, to look up again (by lower-case path).
    owed_stat: HashSet<String>,
    stat_rx: Option<Receiver<Vec<Stat>>>,
    /// Looks at the files on screen now and then (see [`Poller`]).
    poller: Option<Poller>,
    /// The rows drawn last frame (indices into `order`).
    seen: std::ops::Range<usize>,
    sel: HashSet<String>,
    focus: Option<String>,
    anchor: Option<String>,
    /// The prefs `order` was made with.
    shown: Option<Prefs>,
    /// Name filter from the search box.
    pub filter: String,
    shown_filter: String,
    /// The folder sizes the order was sorted with.
    shown_sizes: u64,
    rename: Option<Rename>,
    /// A selected item clicked again: rename it at this time, unless a
    /// double click, another click or a drag comes first.
    rename_at: Option<(String, Instant)>,
    scroll_to_focus: bool,
    /// The list's scroll position last frame.
    scroll_y: f32,
    /// The rows' visible area last frame.
    list_rect: Rect,
    marquee: Option<Marquee>,
    typed: (String, Option<Instant>),
    /// Select (and maybe rename) this name once the folder is read again.
    select_after: Option<(String, bool)>,
    /// The folder has been read once since it was opened.
    read_once: bool,
    /// A folder whose subfolders may have changed, for the sidebar tree.
    pub changed: Option<String>,
    /// Items across (1 in details), and items a page holds, as last drawn:
    /// the arrow keys and Page Up/Down move by these.
    cols: usize,
    page: usize,
    /// Ctrl+wheel turned less than a notch so far.
    wheel: f32,
    /// The tags' generation the list was made with.
    shown_tags: u64,
    /// Search every drive, not just under this folder (with Everything).
    pub everywhere: bool,
    /// Everything's results for the search box, listed instead of the
    /// folder while there are some.
    found: Option<Found>,
    /// The search being (or last) asked of Everything, and when to send it.
    find_key: String,
    find_at: Option<Instant>,
    finding: Option<Receiver<(u64, Option<Found>)>>,
    find_gen: u64,
    /// How long the list last took to sort.
    sort_took: Duration,
}

/// Everything's answer to a search, as entries.
struct Found {
    entries: Vec<Entry>,
    /// Sums up the results, so asking again and getting the same answer
    /// leaves the list (and its sort) alone.
    print: u64,
    /// How long asking and reading the answer took.
    took: Duration,
}

/// Everything is running with its index loaded. Asked again every few
/// seconds, so starting or closing it is noticed.
pub fn everything_on() -> bool {
    use std::sync::Mutex;
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match *last {
        Some((at, on)) if at.elapsed() < Duration::from_secs(3) => on,
        _ => {
            let on = btu_shell::everything::available();
            *last = Some((Instant::now(), on));
            on
        }
    }
}

/// FILETIME to Unix seconds.
fn unix(ft: u64) -> u64 {
    (ft / 10_000_000).saturating_sub(11_644_473_600)
}

/// Ask Everything for `search`: every result, with the size, dates and
/// attributes it has indexed (those it hasn't stay blank; reading them off
/// the disk would take minutes for a big search). `None` if Everything
/// couldn't answer.
fn find(search: &str) -> Option<Found> {
    use std::hash::{Hash, Hasher};
    let t = Instant::now();
    let f = btu_shell::everything::query(search, btu_shell::everything::ALL, Duration::from_secs(60))?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let entries = f
        .hits
        .into_iter()
        .map(|x| {
            (&x.path, x.folder, x.size, x.modified, x.created, x.attributes).hash(&mut h);
            let name = Path::new(&x.path).file_name().map_or_else(|| x.path.clone(), |n| n.to_string_lossy().into_owned());
            Entry {
                key: x.path.to_lowercase(),
                lname: name.to_lowercase(),
                path: x.path,
                dir: x.folder,
                size: if x.folder { 0 } else { x.size.unwrap_or(0) },
                modified: x.modified.map_or(0, unix),
                created: x.created.map_or(0, unix),
                hidden: x.attributes.is_some_and(|a| a & (ATTR_HIDDEN | ATTR_SYSTEM) != 0),
                name,
            }
        })
        .collect();
    Some(Found { entries, print: h.finish(), took: t.elapsed() })
}

impl Default for View {
    fn default() -> View {
        View {
            dir: String::new(),
            entries: Vec::new(),
            order: Vec::new(),
            error: None,
            loading: None,
            generation: 0,
            watch: None,
            watch_mode: (false, 0),
            watch_tried: false,
            reread_at: None,
            owed_read: false,
            owed_stat: HashSet::new(),
            stat_rx: None,
            poller: None,
            seen: 0..0,
            sel: HashSet::new(),
            focus: None,
            anchor: None,
            shown: None,
            filter: String::new(),
            shown_filter: String::new(),
            shown_sizes: 0,
            rename: None,
            rename_at: None,
            scroll_to_focus: false,
            scroll_y: 0.0,
            list_rect: Rect::NOTHING,
            marquee: None,
            typed: (String::new(), None),
            select_after: None,
            read_once: false,
            changed: None,
            cols: 1,
            page: 20,
            wheel: 0.0,
            shown_tags: 0,
            everywhere: false,
            found: None,
            find_key: String::new(),
            find_at: None,
            finding: None,
            find_gen: 0,
            sort_took: Duration::ZERO,
        }
    }
}

impl View {
    pub fn at(dir: &str) -> View {
        let mut v = View::default();
        v.dir = norm_dir(dir);
        v
    }

    /// Open `dir`. Going up selects the folder you came from.
    pub fn navigate(&mut self, dir: &str) {
        let dir = norm_dir(dir);
        if dir.eq_ignore_ascii_case(&self.dir) && self.loading.is_none() && self.error.is_none() {
            return;
        }
        let from = std::mem::replace(&mut self.dir, dir);
        let child = Path::new(&from)
            .parent()
            .filter(|p| p.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(self.dir.trim_end_matches('\\')))
            .and_then(|_| Path::new(&from).file_name())
            .map(|n| n.to_string_lossy().to_lowercase());
        self.entries.clear();
        self.order.clear();
        self.sel.clear();
        self.focus = None;
        self.anchor = None;
        self.rename = None;
        self.rename_at = None;
        self.filter.clear();
        self.found = None;
        self.find_key.clear();
        self.find_at = None;
        self.finding = None;
        self.watch = None;
        self.watch_tried = false;
        self.reread_at = None;
        self.owed_read = false;
        self.owed_stat.clear();
        self.stat_rx = None;
        self.poller = None;
        self.seen = 0..0;
        self.read_once = false;
        self.select_after = child.map(|c| (c, false));
        self.reload();
    }

    /// F5: read the folder again, watch it again if that failed before,
    /// and look up the sizes of files still being written.
    pub fn refresh(&mut self) {
        self.watch_tried = false;
        super::sizes::ask_everything_again(&self.dir);
        self.reload();
    }

    /// Read the folder again (keeping the selection).
    pub fn reload(&mut self) {
        self.owed_read = false;
        self.generation += 1;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        let (dir, g) = (self.dir.clone(), self.generation);
        // A tag's list: its items now, looked up on this thread.
        let tagged = tags::view_id(&dir).map(|id| tags::read(|t| t.get(id).is_some().then(|| t.paths(id))));
        self.shown_tags = tags::generation();
        std::thread::spawn(move || {
            let r = match tagged {
                Some(Some(paths)) => Ok(read_tagged(&paths)),
                Some(None) => Err("This tag has been deleted.".to_string()),
                None => read(&dir),
            };
            let _ = tx.send((g, dir, r));
        });
        self.loading = Some(rx);
        // Search results may have changed too.
        if self.found.is_some() && self.finding.is_none() {
            self.find_at = Some(Instant::now());
        }
    }

    /// What is listed: Everything's results while there are some, else
    /// the folder.
    fn list(&self) -> &[Entry] {
        self.found.as_ref().map_or(&self.entries, |f| &f.entries)
    }

    /// Whether the list shows Everything's results.
    pub fn found_by_everything(&self) -> bool {
        self.found.is_some()
    }

    /// The search to ask Everything for, if it should be asked: there is
    /// text in the box, Everything is running, and this isn't a tag's list
    /// or (searching under the folder) a network folder it doesn't index.
    fn wanted_search(&self) -> Option<String> {
        let text = self.filter.trim();
        if text.is_empty() || self.is_tag() || !everything_on() {
            return None;
        }
        if self.everywhere {
            Some(text.to_string())
        } else if self.dir.is_empty() || self.dir.starts_with("\\\\") {
            None
        } else {
            Some(btu_shell::everything::under(&self.dir, text))
        }
    }

    /// Send the search box's text to Everything once typing pauses, and
    /// take its answer. Without Everything the box filters the folder.
    fn poll_find(&mut self, ctx: &egui::Context) {
        let want = self.wanted_search().unwrap_or_default();
        if want != self.find_key {
            self.find_key = want;
            self.find_gen += 1;
            self.finding = None;
            if self.find_key.is_empty() {
                self.find_at = None;
                if self.found.take().is_some() {
                    self.shown = None;
                }
            } else {
                self.find_at = Some(Instant::now() + Duration::from_millis(150));
            }
        }
        if let Some(at) = self.find_at {
            let now = Instant::now();
            if now >= at {
                self.find_at = None;
                let (tx, rx) = mpsc::channel();
                let (search, g) = (self.find_key.clone(), self.find_gen);
                std::thread::spawn(move || {
                    let _ = tx.send((g, find(&search)));
                });
                self.finding = Some(rx);
            } else {
                ctx.request_repaint_after(at - now);
            }
        }
        if let Some(rx) = &self.finding {
            match rx.try_recv() {
                Ok((g, r)) => {
                    self.finding = None;
                    if g == self.find_gen {
                        // Ask again in a while, so what is added, changed or
                        // deleted meanwhile shows: every 3 s, or less often
                        // for a search so big that asking and sorting take a
                        // while. If Everything didn't answer, the folder is
                        // filtered instead.
                        if let Some(f) = &r {
                            let wait = ((f.took + self.sort_took) * 10).max(Duration::from_secs(3));
                            self.find_at = Some(Instant::now() + wait);
                        }
                        let same = matches!((&r, &self.found), (Some(a), Some(b)) if a.print == b.print);
                        // The list not kept, the old one or the same again.
                        let spare = if same {
                            r
                        } else {
                            self.shown = None;
                            std::mem::replace(&mut self.found, r)
                        };
                        // Freeing a few hundred thousand entries takes a
                        // moment: not on this thread.
                        if spare.as_ref().is_some_and(|o| o.entries.len() > 10_000) {
                            std::thread::spawn(move || drop(spare));
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(30)),
                Err(mpsc::TryRecvError::Disconnected) => self.finding = None,
            }
        }
    }

    /// The items listed, in the order shown (once read and sorted).
    pub fn shown_paths(&self) -> Vec<String> {
        (0..self.order.len()).map(|i| self.row(i).path.clone()).collect()
    }

    /// How many items are listed.
    pub fn shown_count(&self) -> usize {
        self.order.len()
    }

    /// Whether this lists a tag's items rather than a folder.
    pub fn is_tag(&self) -> bool {
        tags::is_view(&self.dir)
    }

    pub fn title(&self) -> String {
        tags::title(&self.dir).unwrap_or_else(|| folder_title(&self.dir))
    }

    pub fn parent(&self) -> Option<String> {
        if self.is_tag() {
            return None;
        }
        Path::new(&self.dir)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
    }

    /// Take a finished read; start watching after the first one.
    fn poll(&mut self, ctx: &egui::Context, prefs: Prefs) {
        if self.dir.is_empty() {
            return;
        }
        if self.loading.is_none() && self.entries.is_empty() && self.error.is_none() && self.shown.is_none() {
            self.reload();
        }
        if let Some(rx) = &self.loading {
            match rx.try_recv() {
                Ok((g, dir, r)) if g == self.generation && dir == self.dir => {
                    self.loading = None;
                    match r {
                        Ok(e) => {
                            if self.read_once {
                                // Read again after a change: the sidebar
                                // may need its subfolders again too.
                                self.changed = Some(self.dir.clone());
                            }
                            self.read_once = true;
                            self.entries = e;
                            self.error = None;
                        }
                        Err(e) => {
                            // Never watch (and so re-read) a folder that
                            // can't be read: that loops, flashing the error.
                            self.watch = None;
                            self.watch_tried = true;
                            self.reread_at = None;
                            if self.read_once && !self.is_tag() && !Path::new(&self.dir).exists() {
                                // It was deleted or moved while open: go to
                                // the nearest folder still there, as
                                // Explorer does.
                                let gone = self.dir.clone();
                                if let Some(up) = Path::new(&gone).ancestors().skip(1).find(|a| a.exists()) {
                                    let up = up.to_string_lossy().into_owned();
                                    self.changed = Path::new(&gone).parent().map(|p| p.to_string_lossy().into_owned());
                                    self.navigate(&up);
                                    return;
                                }
                            }
                            self.entries.clear();
                            self.error = Some(e);
                        }
                    }
                    self.shown = None;
                }
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(50)),
                Err(mpsc::TryRecvError::Disconnected) => self.loading = None,
            }
        }
        self.follow(ctx, prefs);
        if let Some(at) = self.reread_at {
            if Instant::now() >= at && self.loading.is_none() {
                self.reread_at = None;
                self.reload();
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        // Tags changed: a tag's list is read again, a folder sorted again.
        let tagged = self.shown_tags != tags::generation();
        if tagged && self.is_tag() {
            if self.loading.is_none() {
                self.reload();
            }
        } else if tagged {
            self.shown_tags = tags::generation();
            self.shown = None;
        }
        self.poll_find(ctx);
        let sized = prefs.sort == Col::Size && self.shown_sizes != super::sizes::generation();
        if self.shown != Some(prefs) || self.shown_filter != self.filter || sized {
            self.sort(prefs);
        }
    }

    /// Watch the folder as the settings say, and take what changed: items
    /// added, removed or renamed read the folder again; files written to
    /// have just their size and date looked up again; changes further down
    /// go to the folder sizes. Behind other windows, changes the settings
    /// only follow in front wait until the window comes back.
    fn follow(&mut self, ctx: &egui::Context, prefs: Prefs) {
        use crate::settings::Live;
        use btu_shell::watch::{self, Change};
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        // Folder sizes from Everything, when it keeps them: then BTU needn't
        // follow changes under the folder itself.
        let size_shown = (prefs.cols & cols::SIZE != 0 && prefs.mode == ViewMode::Details) || prefs.sort == Col::Size;
        if size_shown && !self.is_tag() && self.found.is_none() && !self.dir.is_empty() && everything_on() {
            super::sizes::want_everything(&self.dir, prefs.live_folder_sizes.now(focused));
        }
        // What to watch.
        let sizes = prefs.live_folder_sizes != Live::Off
            && super::sizes::covers(&self.dir)
            && !super::sizes::everything_serves(&self.dir)
            && super::sizes::follows(&self.dir);
        let mut filter = 0;
        if prefs.live_list != Live::Off || sizes {
            filter |= watch::NAMES;
        }
        if prefs.live_file_sizes != Live::Off || sizes {
            filter |= watch::WRITES;
        }
        let mode = (sizes, filter);
        if self.is_tag() || filter == 0 || self.error.is_some() || !self.read_once {
            self.watch = None;
        } else if self.watch.is_none() && !self.watch_tried || self.watch.is_some() && self.watch_mode != mode {
            self.watch_tried = true;
            self.watch_mode = mode;
            let c = ctx.clone();
            self.watch = watch::Watch::new(&self.dir, sizes, filter, move || c.request_repaint_after(Duration::from_millis(200)));
        }
        if let Some(w) = &self.watch {
            let b = w.take();
            if b.gone {
                self.watch = None;
                self.owed_read = true;
            }
            let here = self.dir.trim_end_matches('\\').to_lowercase();
            let in_here = |p: &str| Path::new(p).parent().is_some_and(|d| d.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(&here));
            self.owed_read |= b.overflow;
            for c in &b.changes {
                match c {
                    Change::Modified(p) if in_here(p) => {
                        if prefs.live_file_sizes != Live::Off {
                            self.owed_stat.insert(p.to_lowercase());
                        }
                    }
                    Change::Modified(_) => {}
                    Change::Added(p) | Change::Removed(p) => self.owed_read |= in_here(p),
                    Change::Renamed(a, b) => self.owed_read |= in_here(a) || in_here(b),
                }
            }
            if sizes && !b.changes.is_empty() || b.overflow {
                super::sizes::changed(&self.dir, b);
            }
        }
        if prefs.live_folder_sizes != Live::Off {
            super::sizes::set_live(prefs.live_folder_sizes.now(focused));
        }
        // Batch bursts of changes (a big copy) into one read every 300 ms.
        if self.owed_read && prefs.live_list.now(focused) {
            self.owed_read = false;
            if self.reread_at.is_none() {
                self.reread_at = Some(Instant::now() + Duration::from_millis(300));
            }
        }
        let on = prefs.live_file_sizes.now(focused);
        self.restat(ctx, on);
        self.poll_shown(ctx, prefs.live_file_sizes != Live::Off && !self.is_tag(), on);
    }

    /// Windows says nothing while a file still open for writing grows, and
    /// the folder's listing keeps its old size: have the files on screen
    /// looked at every so often, by themselves.
    fn poll_shown(&mut self, ctx: &egui::Context, wanted: bool, on: bool) {
        if !wanted || self.found.is_some() {
            self.poller = None;
            return;
        }
        // The list was read again (or changed) and not sorted since: `order`
        // still points into the old entries. Wait for the next sort.
        if self.shown.is_none() {
            return;
        }
        let poller = self.poller.get_or_insert_with(|| Poller::new(ctx));
        let files: Vec<PollFile> = self
            .order
            .get(self.seen.clone())
            .unwrap_or_default()
            .iter()
            .filter_map(|&i| self.entries.get(i))
            .filter(|e| !e.dir)
            .take(200)
            .map(|e| (e.key.clone(), e.path.clone(), e.size, e.modified))
            .collect();
        let found = poller.set(on, files);
        if found.is_empty() {
            return;
        }
        for (k, got) in found {
            if let (Some((size, modified)), Some(e)) = (got, self.entries.iter_mut().find(|e| e.key == k)) {
                e.size = size;
                e.modified = modified;
            }
        }
        self.shown = None;
    }

    /// Look up the files written to again, and those still growing every
    /// second, on another thread; put what comes back in the list.
    fn restat(&mut self, ctx: &egui::Context, on: bool) {
        if let Some(rx) = &self.stat_rx {
            match rx.try_recv() {
                Ok(found) => {
                    self.stat_rx = None;
                    let mut moved = false;
                    for (k, got) in found {
                        let Some((size, modified)) = got else { continue };
                        if let Some(e) = self.entries.iter_mut().find(|e| e.key == k)
                            && (e.size != size || e.modified != modified)
                        {
                            e.size = size;
                            e.modified = modified;
                            moved = true;
                        }
                    }
                    if moved {
                        // Sorted by size or date: sort again.
                        self.shown = None;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(50)),
                Err(mpsc::TryRecvError::Disconnected) => self.stat_rx = None,
            }
        }
        if !on || self.stat_rx.is_some() || self.owed_stat.is_empty() {
            return;
        }
        // Only what is listed (the folder's own files), at most a few hundred.
        let paths: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|e| !e.dir && self.owed_stat.contains(&e.key))
            .take(500)
            .map(|e| (e.key.clone(), e.path.clone()))
            .collect();
        self.owed_stat.clear();
        if paths.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            // By the file itself, not the folder's listing, which lags
            // behind a file still open for writing.
            let found = paths.into_iter().map(|(k, p)| (k, stat(&p))).collect();
            let _ = tx.send(found);
            c.request_repaint();
        });
        self.stat_rx = Some(rx);
    }

    fn sort(&mut self, prefs: Prefs) {
        let started = Instant::now();
        // Everything has already matched its results.
        let f = if self.found.is_some() { String::new() } else { self.filter.to_lowercase() };
        let e = self.list();
        let mut order: Vec<usize> = (0..e.len())
            .filter(|&i| (prefs.show_hidden || !e[i].hidden) && (f.is_empty() || e[i].lname.contains(&f)))
            .collect();
        let ext = |s: &str| {
            Path::new(s)
                .extension()
                .map(|x| x.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        };
        // A folder's size, from Everything or once it has been scanned.
        let sized: std::collections::HashMap<usize, u64> = if prefs.sort == Col::Size {
            order
                .iter()
                .filter(|&&i| e[i].dir)
                .filter_map(|&i| super::sizes::bytes(&e[i].path).map(|b| (i, b)))
                .collect()
        } else {
            Default::default()
        };
        let bytes = |i: usize| if e[i].dir { sized.get(&i).copied() } else { Some(e[i].size) };
        // By tag: where each item's first tag is in the list; untagged last.
        let tag_rank: std::collections::HashMap<usize, usize> = if prefs.sort == Col::Tags {
            tags::read(|t| {
                order
                    .iter()
                    .map(|&i| (i, t.of(&e[i].path).first().and_then(|g| t.tags.iter().position(|x| x.id == g.id)).unwrap_or(usize::MAX)))
                    .collect()
            })
        } else {
            Default::default()
        };
        order.sort_by(|&a, &b| {
            let (x, y) = (&e[a], &e[b]);
            // Folders first whichever way the list is sorted, as in Explorer.
            let o = match prefs.sort {
                Col::Name => natural(&x.name, &y.name),
                Col::Modified => x.modified.cmp(&y.modified),
                Col::Created => x.created.cmp(&y.created),
                Col::Type => ext(&x.name).cmp(&ext(&y.name)),
                Col::Size => bytes(a).cmp(&bytes(b)),
                Col::Tags => tag_rank.get(&a).cmp(&tag_rank.get(&b)),
                Col::Drive => drive_letter(&x.path).cmp(&drive_letter(&y.path)),
                Col::Path => natural(&x.path, &y.path),
            }
            .then_with(|| natural(&x.name, &y.name));
            y.dir.cmp(&x.dir).then(if prefs.ascending { o } else { o.reverse() })
        });
        self.order = order;
        self.sort_took = started.elapsed();
        self.shown = Some(prefs);
        self.shown_filter = self.filter.clone();
        self.shown_sizes = super::sizes::generation();
        // Forget what has gone; pick up what was asked for.
        // The fields, not `list()`, so `sel` and `focus` can change meanwhile.
        let listed = self.found.as_ref().map_or(&self.entries, |f| &f.entries);
        let live: HashSet<&str> = listed.iter().map(|e| e.key.as_str()).collect();
        self.sel.retain(|k| live.contains(k.as_str()));
        if self.focus.as_ref().is_some_and(|f| !live.contains(f.as_str())) {
            self.focus = None;
        }
        if let Some((name, rename)) = self.select_after.clone()
            && let Some(e) = self.list().iter().find(|e| e.lname == name).cloned()
        {
            self.select_after = None;
            self.sel = HashSet::from([e.key.clone()]);
            self.focus = Some(e.key.clone());
            self.anchor = self.focus.clone();
            self.scroll_to_focus = true;
            if rename {
                self.rename = Some(Rename {
                    path: e.path.clone(),
                    text: e.name.clone(),
                    started: false,
                });
            }
        }
    }

    fn row(&self, i: usize) -> &Entry {
        &self.list()[self.order[i]]
    }

    fn focus_index(&self) -> Option<usize> {
        let f = self.focus.as_ref()?;
        (0..self.order.len()).find(|&i| &self.row(i).key == f)
    }

    /// Paths of the selected items, in list order.
    pub fn selected(&self) -> Vec<String> {
        // Asked every frame; a search can list hundreds of thousands.
        if self.sel.is_empty() {
            return Vec::new();
        }
        (0..self.order.len())
            .map(|i| self.row(i))
            .filter(|e| self.sel.contains(&e.key))
            .map(|e| e.path.clone())
            .collect()
    }

    fn selected_entries(&self) -> Vec<&Entry> {
        if self.sel.is_empty() {
            return Vec::new();
        }
        (0..self.order.len())
            .map(|i| self.row(i))
            .filter(|e| self.sel.contains(&e.key))
            .collect()
    }

    fn set_focus(&mut self, i: usize, shift: bool, ctrl: bool) {
        if self.order.is_empty() {
            return;
        }
        let i = i.min(self.order.len() - 1);
        let key = self.row(i).key.clone();
        if shift {
            let a = self
                .anchor
                .as_ref()
                .and_then(|a| (0..self.order.len()).find(|&j| &self.row(j).key == a))
                .unwrap_or(i);
            if !ctrl {
                self.sel.clear();
            }
            let (lo, hi) = (a.min(i), a.max(i));
            for j in lo..=hi {
                self.sel.insert(self.row(j).key.clone());
            }
        } else if !ctrl {
            self.sel = HashSet::from([key.clone()]);
            self.anchor = Some(key.clone());
        }
        self.focus = Some(key);
        self.scroll_to_focus = true;
    }

    fn click(&mut self, i: usize, m: egui::Modifiers) {
        let key = self.row(i).key.clone();
        if m.shift {
            self.set_focus(i, true, m.command);
        } else if m.command {
            if !self.sel.remove(&key) {
                self.sel.insert(key.clone());
            }
            self.focus = Some(key.clone());
            self.anchor = Some(key);
        } else {
            self.set_focus(i, false, false);
        }
        self.scroll_to_focus = false;
    }

    /// Begin a selection rectangle at `start` (y from the top of the rows).
    fn marquee_start(&mut self, start: egui::Pos2, m: egui::Modifiers) {
        let base = if m.command || m.shift { self.sel.clone() } else { HashSet::new() };
        self.sel = base.clone();
        self.marquee = Some(Marquee { start, base });
        self.rename = None;
        self.rename_at = None;
    }

    /// The rectangle now spans rows-space y from its start to `y`: select
    /// the rows it touches, plus what was kept from before.
    fn marquee_to(&mut self, y: f32, row_h: f32) {
        let Some(m) = &self.marquee else { return };
        let (lo, hi) = (m.start.y.min(y), m.start.y.max(y));
        let mut sel = m.base.clone();
        let n = self.order.len();
        let first = (lo / row_h).floor().max(0.0) as usize;
        let mut touched = None;
        if hi > lo {
            for i in first..n {
                if i as f32 * row_h >= hi {
                    break;
                }
                sel.insert(self.row(i).key.clone());
                touched = Some(i);
            }
        }
        // Focus follows the pointer's end of the rectangle.
        let end = if y < m.start.y { (first < n && hi > lo).then_some(first) } else { touched };
        self.sel = sel;
        if let Some(i) = end {
            let key = self.row(i).key.clone();
            self.anchor = Some(key.clone());
            self.focus = Some(key);
        }
    }

    /// The grid's selection rectangle spans `[x0, y0, x1, y1]` (from the
    /// grid's top left): select the cells it touches, plus what was kept.
    fn marquee_cells(&mut self, r: [f32; 4], cell: egui::Vec2, cols: usize) {
        let Some(m) = &self.marquee else { return };
        let mut sel = m.base.clone();
        let n = self.order.len();
        let [x0, y0, x1, y1] = r;
        if x1 > x0 && y1 > y0 {
            let (c0, c1) = ((x0 / cell.x).floor().max(0.0) as usize, ((x1 / cell.x).ceil() as usize).min(cols));
            let (r0, r1) = ((y0 / cell.y).floor().max(0.0) as usize, (y1 / cell.y).ceil() as usize);
            for row in r0..r1 {
                for c in c0..c1 {
                    let i = row * cols + c;
                    if i < n {
                        sel.insert(self.row(i).key.clone());
                    }
                }
            }
        }
        self.sel = sel;
    }

    fn select_all(&mut self) {
        self.sel = (0..self.order.len()).map(|i| self.row(i).key.clone()).collect();
    }

    /// Jump to the next item whose name starts with what was just typed.
    fn type_ahead(&mut self, text: &str) {
        let now = Instant::now();
        if self.typed.1.is_none_or(|t| now - t > Duration::from_millis(900)) {
            self.typed.0.clear();
        }
        self.typed.0.push_str(&text.to_lowercase());
        self.typed.1 = Some(now);
        let want = self.typed.0.clone();
        let n = self.order.len();
        let start = self.focus_index().map_or(0, |i| if want.chars().count() == 1 { i + 1 } else { i });
        if let Some(i) = (0..n).map(|k| (start + k) % n).find(|&i| self.row(i).lname.starts_with(&want)) {
            self.set_focus(i, false, false);
        }
    }

    /// The slow second click's rename, once its time has come (and the
    /// item is still the only one selected).
    fn slow_rename(&mut self, ctx: &egui::Context) {
        let Some((key, at)) = &self.rename_at else { return };
        let now = Instant::now();
        if now < *at {
            ctx.request_repaint_after(*at - now);
            return;
        }
        let still = self.sel.len() == 1 && self.sel.contains(key) && self.focus.as_ref() == Some(key);
        self.rename_at = None;
        if still && self.rename.is_none() && self.marquee.is_none() {
            self.start_rename();
        }
    }

    fn start_rename(&mut self) {
        if let Some(i) = self.focus_index().or_else(|| (!self.order.is_empty()).then_some(0)) {
            let e = self.row(i).clone();
            self.sel = HashSet::from([e.key.clone()]);
            self.focus = Some(e.key);
            self.rename = Some(Rename {
                path: e.path,
                text: e.name,
                started: false,
            });
        }
    }
}

/// A folder's name as a tab or breadcrumb shows it: drives as
/// "Local disk (C:)".
pub fn folder_title(dir: &str) -> String {
    let p = Path::new(dir);
    match p.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => {
            let root = dir.trim_end_matches('\\');
            if root.is_empty() {
                return "This PC".into();
            }
            let b = root.as_bytes();
            let letter = b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
            let label = letter.then(|| drive_label(root)).filter(|l| !l.is_empty());
            format!("{} ({root})", label.as_deref().unwrap_or("Local disk"))
        }
    }
}

/// The name drive `root` ("D:") was given, or "" for none (or no such
/// drive). Kept for a few seconds: the sidebar names every drive every
/// frame, and asking Windows each time (for every drive) took ~2 ms a frame.
fn drive_label(root: &str) -> String {
    use std::collections::HashMap;
    use std::sync::Mutex;
    const KEEP: Duration = Duration::from_secs(5);
    static LABELS: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);
    let key = root.to_ascii_uppercase();
    let mut labels = LABELS.lock().unwrap_or_else(|e| e.into_inner());
    let labels = labels.get_or_insert_with(HashMap::new);
    if let Some((at, l)) = labels.get(&key)
        && at.elapsed() < KEEP
    {
        return l.clone();
    }
    let l = btu_scan::drives::info(format!("{key}\\")).label;
    labels.insert(key, (Instant::now(), l.clone()));
    l
}

/// Something the folder view asks the window to do.
#[derive(Clone, Debug)]
pub enum Act {
    Open(Vec<String>),
    NewTab(String),
    /// Open a folder in a window of its own.
    NewWindow(String),
    OpenWith(String),
    Clip(Vec<String>, bool),
    Paste(String),
    Delete(Vec<String>, bool),
    Rename(String, String),
    NewFolder(String),
    Properties(String),
    /// Windows' own right-click menu for these items (all in one folder).
    ShellMenu(Vec<String>),
    /// Windows' own right-click menu for this folder's empty space.
    ShellBackground(String),
    Terminal(String),
    CopyPath(Vec<String>),
    Pin(String),
    Unpin(String),
    Path(String, PathAct),
    Commander(String),
    /// Files dropped on `folder` (dragged inside the window or from
    /// another program).
    DropInto(Vec<String>, String),
    /// Show a folder in the tab's other pane (splitting the tab if needed).
    OtherPane(String),
    /// Show the folder `path` is in, with it selected.
    Locate(String),
    StartRename,
    Refresh,
    Back,
    Forward,
    Up,
    /// Make this folder's view the default for every folder without its own.
    DefaultView(String),
    /// Show this folder the default way again.
    ResetView(String),
    /// Open (root, folder) in the sidebar tree and everything below it.
    ExpandAll(String, String),
    /// Close (root, folder) in the sidebar tree and everything below it.
    CollapseAll(String, String),
    /// Put a tag on these items (true) or take it off.
    Tag(Vec<String>, u32, bool),
    /// Make a tag with this name (or find it) and put it on these items.
    NewTag(Vec<String>, String),
    /// List a tag's items, here or in a new tab.
    OpenTag(u32, bool),
    TagColor(u32, [u8; 3]),
    /// Move a tag in the list, (from, to).
    TagMove(usize, usize),
    TagDelete(u32),
    /// Open Settings at its Tags part.
    TagSettings,
}

/// Windows' own right-click menu, to show once the frame is drawn.
#[derive(Clone, Debug)]
pub enum ShellMenu {
    Items(Vec<String>),
    Background(String),
}

/// Files being dragged inside the window.
pub struct DragFiles(pub Vec<String>);

/// What dropping `paths` on `dest` does, as in Explorer: Ctrl copies,
/// Shift moves, otherwise move within a drive and copy between drives.
/// `None` when it would do nothing (dropped where they already are, or a
/// folder onto itself).
pub fn drop_op(paths: &[String], dest: &str, m: egui::Modifiers) -> Option<Op> {
    let low = |p: &str| p.trim_end_matches('\\').to_lowercase();
    let d = low(dest);
    if paths.is_empty() || d.is_empty() {
        return None;
    }
    let pointless = paths.iter().all(|p| {
        let parent = Path::new(p).parent().map(|x| low(&x.to_string_lossy())).unwrap_or_default();
        parent == d
    }) || paths.iter().any(|p| d == low(p) || d.starts_with(&format!("{}\\", low(p))));
    if pointless {
        return None;
    }
    let drive = |p: &str| p.chars().take(2).collect::<String>().to_lowercase();
    Some(if m.ctrl {
        Op::Copy
    } else if m.shift || paths.iter().all(|p| drive(p) == drive(dest)) {
        Op::Move
    } else {
        Op::Copy
    })
}

/// Files dragged past the window's edge: they leave egui's drag and go to
/// the shell's (`App::drag_out`), to be dropped in Explorer or any program.
pub fn leaving_window(ctx: &egui::Context) -> Option<Vec<String>> {
    let d = egui::DragAndDrop::payload::<DragFiles>(ctx)?;
    let (down, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
    if !down || pos.is_some_and(|p| ctx.content_rect().shrink(1.0).contains(p)) {
        return None;
    }
    let paths = d.0.clone();
    egui::DragAndDrop::clear_payload(ctx);
    Some(paths)
}

/// While files are dragged: how many, next to the pointer.
pub fn drag_ghost(ctx: &egui::Context) {
    let Some(d) = egui::DragAndDrop::payload::<DragFiles>(ctx) else { return };
    let Some(pos) = ctx.pointer_latest_pos() else { return };
    let text = match d.0.as_slice() {
        [one] => Path::new(one).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        many => format!("{} items", many.len()),
    };
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("drag_ghost")));
    let g = painter.layout_no_wrap(text, egui::FontId::proportional(12.5), TEXT());
    let r = Rect::from_min_size(pos + vec2(14.0, 10.0), g.size() + vec2(16.0, 10.0));
    painter.rect(r, 6, SURFACE(), Stroke::new(1.0, ACCENT()), egui::StrokeKind::Inside);
    painter.galley(r.min + vec2(8.0, 5.0), g, TEXT());
}

/// A file operation finished on its worker thread.
pub struct OpDone {
    pub what: String,
    pub result: Result<Outcome, String>,
    /// Select this (folder, name) when the folder is read again.
    pub select: Option<(String, String)>,
    /// What goes in the history once it is done.
    pub hist: Vec<HistEntry>,
}

/// History entries for `op` on `paths` into `dir`, made before it runs (the
/// sources are gone after a move or delete). At most 1000.
fn op_history(op: Op, paths: &[String], dir: &str) -> Vec<HistEntry> {
    let kind = match op {
        Op::Copy => HistKind::Copied,
        Op::Move => HistKind::Moved,
        Op::Delete { recycle: true } => HistKind::Recycled,
        Op::Delete { recycle: false } => HistKind::Deleted,
    };
    paths
        .iter()
        .take(1000)
        .map(|p| {
            let to = (!dir.is_empty()).then(|| {
                let name = Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                Path::new(dir).join(name).to_string_lossy().into_owned()
            });
            HistEntry::new(0, kind, p.clone(), to, btu_shell::disk_path(p).is_dir())
        })
        .collect()
}

fn file_op(app: &mut App, ctx: &egui::Context, what: String, select: Option<(String, String)>, hist: Vec<HistEntry>, work: impl FnOnce() -> Result<Outcome, String> + Send + 'static) {
    let tx = app.ops_tx.clone();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let result = work();
        let _ = tx.send(OpDone { what, result, select, hist });
        ctx.request_repaint();
    });
}

fn count(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// Finished file operations: report failures, re-read the folders shown.
pub fn poll_ops(app: &mut App) {
    while let Ok(d) = app.ops_rx.try_recv() {
        // Folders deleted, moved or copied: the tree shows them as they are now.
        for e in d.hist.iter().filter(|e| e.dir) {
            app.tree.parent_changed(&e.path);
            if let Some(to) = &e.to {
                app.tree.parent_changed(to);
            }
        }
        match d.result {
            Ok(Outcome::Done) => {
                // A folder renamed while open (from the sidebar tree): its
                // panes go on showing it under its new name.
                for e in d.hist.iter().filter(|e| e.dir && e.kind == HistKind::Renamed) {
                    let Some(to) = &e.to else { continue };
                    let from = e.path.trim_end_matches('\\').to_lowercase();
                    for p in app.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()) {
                        let dir = p.ex.dir.trim_end_matches('\\').to_lowercase();
                        if dir == from || dir.starts_with(&format!("{from}\\")) {
                            let rest = p.ex.dir.trim_end_matches('\\').get(e.path.trim_end_matches('\\').len()..).unwrap_or("");
                            let new = format!("{}{rest}", to.trim_end_matches('\\'));
                            p.ex.navigate(&new);
                        }
                    }
                }
                tags::follow(&d.hist);
                for e in d.hist {
                    app.record(e);
                }
            }
            Ok(Outcome::Aborted) => app.toast(format!("{}: stopped", d.what), false),
            Err(e) => app.toast(format!("{}: {e}", d.what), false),
        }
        for p in app.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()) {
            if !p.ex.dir.is_empty() {
                if let Some((dir, name)) = &d.select
                    && dir.eq_ignore_ascii_case(&p.ex.dir)
                {
                    p.ex.select_after = Some((name.to_lowercase(), false));
                }
                p.ex.reload();
            }
        }
    }
}

pub fn apply(app: &mut App, ctx: &egui::Context, a: Act) -> Result<Option<String>, String> {
    match a {
        Act::Open(paths) => {
            let (dirs, files): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| btu_shell::disk_path(p).is_dir());
            for f in &files {
                btu_shell::open(f)?;
                app.record(HistEntry::new(0, HistKind::File, f.clone(), None, false));
            }
            if let Some((first, rest)) = dirs.split_first() {
                chrome::open_folder(app, first, false);
                for d in rest {
                    chrome::open_folder(app, d, true);
                }
            }
            Ok(None)
        }
        Act::NewTab(d) => {
            chrome::open_folder(app, &d, true);
            Ok(None)
        }
        Act::NewWindow(d) => {
            super::open_window(&app.store, &d)?;
            Ok(None)
        }
        Act::OpenWith(p) => {
            btu_shell::open_with(&p)?;
            app.record(HistEntry::new(0, HistKind::File, p, None, false));
            Ok(None)
        }
        Act::Locate(p) => {
            let path = Path::new(&p);
            let Some(dir) = path.parent().map(|d| d.to_string_lossy().into_owned()) else {
                return Err(format!("{p} has no folder above it"));
            };
            if !btu_shell::disk_path(&dir).is_dir() {
                return Err(format!("{dir} is not there any more"));
            }
            chrome::open_folder(app, &dir, false);
            if let Some(n) = path.file_name() {
                let v = &mut app.pane_mut().ex;
                v.select_after = Some((n.to_string_lossy().to_lowercase(), false));
                // Picked up when the folder is sorted again, even if it is
                // the one already shown.
                v.shown = None;
            }
            Ok(None)
        }
        Act::Clip(paths, _) if paths.is_empty() => Ok(None),
        Act::Clip(paths, cut) => {
            btu_shell::clipboard::set_files(&paths, cut)?;
            app.cut = if cut { paths.iter().map(|p| p.to_lowercase()).collect() } else { HashSet::new() };
            Ok(Some(format!("{} {}", count(paths.len(), "item"), if cut { "cut" } else { "copied" })))
        }
        Act::Paste(dir) => {
            let Some((paths, cut)) = btu_shell::clipboard::get_files() else {
                // Files copied out of a remote desktop or Hyper-V session
                // have no paths; Windows' own paste writes them out.
                if btu_shell::clipboard::has_virtual_files() && !tags::is_view(&dir) {
                    btu_shell::menu::paste_into(&dir)?;
                    return Ok(None);
                }
                return Err("there are no files on the clipboard".into());
            };
            // Pasted into a tag's list: tagged, not copied.
            if let Some(id) = tags::view_id(&dir) {
                return apply(app, ctx, Act::Tag(paths, id, true));
            }
            if cut {
                app.cut.clear();
            }
            let what = format!("{} {}", if cut { "Moving" } else { "Copying" }, count(paths.len(), "item"));
            let select = paths
                .first()
                .and_then(|p| Path::new(p).file_name())
                .map(|n| (dir.clone(), n.to_string_lossy().into_owned()));
            let op = if cut { Op::Move } else { Op::Copy };
            let hist = op_history(op, &paths, &dir);
            file_op(app, ctx, what, select, hist, move || fileop::transfer(op, &paths, &dir));
            Ok(None)
        }
        Act::DropInto(paths, dir) if tags::is_view(&dir) => match tags::view_id(&dir) {
            Some(id) => apply(app, ctx, Act::Tag(paths, id, true)),
            None => Ok(None),
        },
        Act::DropInto(paths, dir) => {
            let Some(op) = drop_op(&paths, &dir, ctx.input(|i| i.modifiers)) else {
                return Ok(None);
            };
            let what = format!("{} {}", if op == Op::Move { "Moving" } else { "Copying" }, count(paths.len(), "item"));
            let select = paths
                .first()
                .and_then(|p| Path::new(p).file_name())
                .map(|n| (dir.clone(), n.to_string_lossy().into_owned()));
            let hist = op_history(op, &paths, &dir);
            file_op(app, ctx, what, select, hist, move || fileop::transfer(op, &paths, &dir));
            Ok(None)
        }
        Act::OtherPane(dir) => {
            chrome::show_in_other_pane(app, &dir);
            Ok(None)
        }
        Act::Delete(paths, recycle) => {
            if paths.is_empty() {
                return Ok(None);
            }
            let what = format!("Deleting {}", count(paths.len(), "item"));
            let op = Op::Delete { recycle };
            let hist = op_history(op, &paths, "");
            file_op(app, ctx, what, None, hist, move || fileop::transfer(op, &paths, ""));
            Ok(None)
        }
        Act::Rename(from, to) => {
            let dir = Path::new(&from).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let what = format!("Renaming {}", Path::new(&from).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            let new = Path::new(&dir).join(&to).to_string_lossy().into_owned();
            let hist = vec![HistEntry::new(0, HistKind::Renamed, from.clone(), Some(new), btu_shell::disk_path(&from).is_dir())];
            file_op(app, ctx, what, Some((dir, to.clone())), hist, move || fileop::rename(&from, &to));
            Ok(None)
        }
        Act::NewFolder(dir) | Act::Terminal(dir) | Act::Properties(dir) if tags::is_view(&dir) => Ok(None),
        Act::NewFolder(dir) => {
            let mut name = "New folder".to_string();
            let mut n = 2;
            while Path::new(&dir).join(&name).exists() {
                name = format!("New folder ({n})");
                n += 1;
            }
            let made = Path::new(&dir).join(&name);
            std::fs::create_dir(&made).map_err(|e| format!("can't make a folder here: {e}"))?;
            app.record(HistEntry::new(0, HistKind::Created, made.to_string_lossy().into_owned(), None, true));
            let v = &mut app.pane_mut().ex;
            v.select_after = Some((name.to_lowercase(), true));
            v.reload();
            Ok(None)
        }
        Act::Properties(p) => btu_shell::properties(&p).map(|_| None),
        // Shown once the frame is drawn: the menu runs its own message loop.
        Act::ShellMenu(paths) => {
            app.shell_menu = Some(ShellMenu::Items(paths));
            Ok(None)
        }
        Act::ShellBackground(dir) => {
            app.shell_menu = Some(ShellMenu::Background(dir));
            Ok(None)
        }
        Act::Terminal(d) => btu_shell::open_terminal(&d).map(|_| None),
        Act::CopyPath(paths) => {
            let text = paths.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>().join("\r\n");
            ctx.copy_text(text);
            Ok(Some(format!("copied {}", if paths.len() == 1 { "the path".to_string() } else { format!("{} paths", paths.len()) })))
        }
        Act::Pin(d) => {
            if !app.settings.pins.iter().any(|p| p.eq_ignore_ascii_case(&d)) {
                app.settings.pins.push(d);
                app.save_settings();
            }
            Ok(None)
        }
        Act::Unpin(d) => {
            app.settings.pins.retain(|p| !p.eq_ignore_ascii_case(&d));
            app.save_settings();
            Ok(None)
        }
        Act::Path(p, act) => menu::apply(app, ctx, menu::Request::Path(p, act)).map(Some),
        Act::Commander(d) => {
            app.commander.navigate(Some(d));
            app.tab = Tab::Commander;
            Ok(None)
        }
        Act::StartRename => {
            app.pane_mut().ex.start_rename();
            Ok(None)
        }
        Act::Refresh => {
            refresh_all(app);
            Ok(None)
        }
        Act::Back => {
            chrome::back(app);
            Ok(None)
        }
        Act::Forward => {
            chrome::forward(app);
            Ok(None)
        }
        Act::Up => {
            chrome::up(app);
            Ok(None)
        }
        Act::DefaultView(dir) => {
            app.settings.make_default(&dir);
            app.save_settings();
            Ok(Some("Folders without their own view now show this one".into()))
        }
        Act::ResetView(dir) => {
            app.settings.folders.remove(&crate::settings::folder_key(&dir));
            app.save_settings();
            Ok(None)
        }
        Act::ExpandAll(root, dir) => {
            app.tree.expand_all(&root, &dir, ctx);
            Ok(None)
        }
        Act::CollapseAll(root, dir) => {
            app.tree.collapse_all(&root, &dir);
            Ok(None)
        }
        Act::Tag(paths, id, on) => {
            if paths.is_empty() {
                return Ok(None);
            }
            tags::edit(|t| t.set(&paths, id, on))?;
            let name = tags::read(|t| t.get(id).map(|t| t.name.clone())).unwrap_or_default();
            let what = count(paths.len(), "item");
            Ok(Some(if on { format!("Tagged {what} with {name}") } else { format!("Took {name} off {what}") }))
        }
        Act::NewTag(paths, name) => {
            let id = tags::edit(|t| t.find_or_create(&name)).and_then(|r| r)?;
            apply(app, ctx, Act::Tag(paths, id, true))
        }
        Act::OpenTag(id, new_tab) => {
            chrome::open_folder(app, &tags::view_dir(id), new_tab);
            Ok(None)
        }
        Act::TagColor(id, c) => tags::edit(|t| t.recolor(id, c)).map(|_| None),
        Act::TagMove(from, to) => tags::edit(|t| t.reorder(from, to)).map(|_| None),
        Act::TagDelete(id) => {
            let name = tags::read(|t| t.get(id).map(|t| t.name.clone())).unwrap_or_default();
            tags::edit(|t| t.delete(id))?;
            Ok(Some(format!("Deleted the tag {name}")))
        }
        Act::TagSettings => {
            app.prefs.section = super::prefs::Section::Tags;
            app.tab = Tab::Settings;
            Ok(None)
        }
    }
}

/// F5 or the Refresh button: read every folder shown in this tab again,
/// the sidebar's folders and the drives too, and say so (a folder that
/// hasn't changed looks just the same afterwards).
pub fn refresh_all(app: &mut App) {
    let cur = app.cur;
    let mut n = 0;
    for p in app.tabs[cur].panes.iter_mut() {
        if !p.ex.dir.is_empty() {
            p.ex.refresh();
            n += 1;
        }
    }
    app.tree.refresh_all();
    app.drives = super::drives::list();
    app.toast(if n > 1 { "Read both folders again" } else { "Read the folder again" }, true);
}

/// The folder view for the current tab.
pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let saved = app.settings.prefs_for(&app.pane().ex.dir);
    let salt = (app.cur, app.tabs[app.cur].active);
    let mut v = std::mem::take(&mut app.pane_mut().ex);
    // Everything's results come from many folders: show where each is.
    let mut prefs = saved;
    if v.found_by_everything() {
        prefs.cols |= cols::PATH;
    }
    if !v.dir.is_empty() && !v.is_tag() {
        app.last_folder = v.dir.clone();
    }
    // The saved view: the columns shown don't change the order, so showing
    // Full path for a search mustn't sort it all again.
    v.poll(ctx, saved);
    if let Some(d) = v.changed.take() {
        app.tree.refresh(&d, ctx);
    }
    // The Enter or Esc that ends a rename mustn't also act on the list.
    let was_renaming = v.rename.is_some();
    v.slow_rename(ctx);
    let mut acts = Vec::new();
    let mut new_prefs = prefs;
    // Files dropped from other programs land in the pane with the keyboard.
    if app.pane_focus && !app.drops.is_empty() && !v.dir.is_empty() {
        acts.push(Act::DropInto(std::mem::take(&mut app.drops), v.dir.clone()));
    }
    let nav = app.pane().can_nav();
    let own = app.settings.folders.contains_key(&crate::settings::folder_key(&v.dir));
    if app.settings.explorer.drive_strip {
        drive_strip(&v, app, ui, &mut acts, salt);
    }
    command_bar(&v, ui, &mut new_prefs, &mut acts, salt, nav, own);
    let bar = status_bar(&v, ui, salt);
    // Messages go at the right end of the right-most bar.
    if app.status_rect.is_none_or(|r| bar.right() > r.right()) {
        app.status_rect = Some(bar);
    }
    egui::CentralPanel::default()
        .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 0)))
        .show(ui, |ui| {
            if !v.dir.is_empty()
                && let Some(m) = wheel_mode(&mut v, ui, new_prefs.mode)
            {
                new_prefs.mode = m;
            }
            list(&mut v, app, ui, &mut acts, salt);
        });
    if app.pane_focus && !ctx.egui_wants_keyboard_input() && v.rename.is_none() && !was_renaming {
        keys(&mut v, app, ctx, &mut acts);
    }
    if new_prefs != prefs {
        // The Full path column added for the search isn't saved.
        new_prefs.cols = (new_prefs.cols & !cols::PATH) | (saved.cols & cols::PATH);
        app.settings.set_view(&v.dir, new_prefs.view());
        app.save_settings();
    }
    app.pane_mut().ex = v;
    for a in acts {
        match apply(app, ctx, a) {
            Ok(Some(m)) => app.toast(m, true),
            Ok(None) => {}
            Err(e) => app.toast(e, false),
        }
    }
}

fn keys(v: &mut View, app: &mut App, ctx: &egui::Context, acts: &mut Vec<Act>) {
    let paste_key = std::mem::take(&mut app.paste_key);
    let (events, m) = ctx.input(|i| (i.events.clone(), i.modifiers));
    let page = v.page.max(1) as isize;
    let across = v.cols.max(1) as isize;
    let n = v.order.len();
    let fi = v.focus_index();
    // Ctrl+Shift+C copies the selected items' paths (the folder's when
    // nothing is selected). egui may send it as Copy, as a key, or both.
    let mut copy_path = false;
    for e in events {
        match e {
            egui::Event::Copy if m.shift && m.command => copy_path = true,
            egui::Event::Copy => acts.push(Act::Clip(v.selected(), false)),
            // egui turns Shift+Del into Cut (and sends no Delete key): delete
            // for good instead, as Explorer does.
            egui::Event::Cut if m.shift && !m.command => acts.push(delete_act(v, app, false)),
            egui::Event::Cut => acts.push(Act::Clip(v.selected(), true)),
            egui::Event::Key { key, pressed: true, modifiers: m, .. } => {
                let next = |d: isize| fi.map_or(0, |i| (i as isize + d).clamp(0, n.saturating_sub(1) as isize) as usize);
                match key {
                    Key::ArrowDown if !m.alt => v.set_focus(next(across), m.shift, m.command),
                    Key::ArrowUp if !m.alt => v.set_focus(next(-across), m.shift, m.command),
                    Key::ArrowRight if !m.alt && across > 1 => v.set_focus(next(1), m.shift, m.command),
                    Key::ArrowLeft if !m.alt && across > 1 => v.set_focus(next(-1), m.shift, m.command),
                    Key::PageDown => v.set_focus(next(page), m.shift, m.command),
                    Key::PageUp => v.set_focus(next(-page), m.shift, m.command),
                    Key::Home => v.set_focus(0, m.shift, m.command),
                    Key::End => v.set_focus(n.saturating_sub(1), m.shift, m.command),
                    Key::Space if m.command => {
                        if let Some(f) = v.focus.clone()
                            && !v.sel.remove(&f)
                        {
                            v.sel.insert(f);
                        }
                    }
                    Key::Enter if m.alt => {
                        let s = v.selected();
                        acts.push(Act::Properties(s.first().cloned().unwrap_or_else(|| v.dir.clone())));
                    }
                    Key::Enter => {
                        let s = v.selected();
                        if !s.is_empty() {
                            acts.push(Act::Open(s));
                        }
                    }
                    Key::F2 => v.start_rename(),
                    Key::Delete => acts.push(delete_act(v, app, !m.shift)),
                    Key::A if m.command => v.select_all(),
                    Key::C if m.command && m.shift => copy_path = true,
                    Key::N if m.command && m.shift => acts.push(Act::NewFolder(v.dir.clone())),
                    Key::V if m.command => {} // handled via `paste_key` / Event::Paste
                    _ => {}
                }
            }
            egui::Event::Paste(_) => {
                if btu_shell::clipboard::can_paste() {
                    acts.push(Act::Paste(v.dir.clone()));
                }
            }
            egui::Event::Text(t) if !m.command && !m.alt && t.trim() == t && !t.is_empty() => v.type_ahead(&t),
            _ => {}
        }
    }
    if copy_path {
        let s = v.selected();
        acts.push(Act::CopyPath(if s.is_empty() { vec![v.dir.clone()] } else { s }));
    }
    // Ctrl+V with only files on the clipboard gives egui no event.
    if paste_key && !ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_)))) && btu_shell::clipboard::can_paste() {
        acts.push(Act::Paste(v.dir.clone()));
    }
}

/// What Del does: the folder picked in the sidebar tree when the keyboard
/// is there (see `App::tree_del`), else the selected items.
fn delete_act(v: &View, app: &App, recycle: bool) -> Act {
    match &app.tree_del {
        Some(t) if t.trim_end_matches('\\').eq_ignore_ascii_case(v.dir.trim_end_matches('\\')) => Act::Delete(vec![t.clone()], recycle),
        _ => Act::Delete(v.selected(), recycle),
    }
}

/// A row of drive buttons (icon and letter) above the pane: click to open
/// the drive here, middle-click for a new tab.
fn drive_strip(v: &View, app: &mut App, ui: &mut egui::Ui, acts: &mut Vec<Act>, salt: (usize, usize)) {
    let here = drive_letter(&v.dir);
    let drives: Vec<(char, String, String)> = app
        .drives
        .iter()
        .filter(|d| d.total.is_some())
        .filter_map(|d| {
            let l = drive_letter(&d.root)?;
            let tip = match (d.free, d.total) {
                (Some(f), Some(t)) => format!("{}\n{} free of {}", folder_title(&d.root), human_bytes(f), human_bytes(t)),
                _ => folder_title(&d.root),
            };
            Some((l, d.root.clone(), tip))
        })
        .collect();
    if drives.is_empty() {
        return;
    }
    egui::Panel::top(("ex_drives", salt))
        .frame(egui::Frame::new().inner_margin(egui::Margin { left: 10, right: 10, top: 4, bottom: 0 }))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (l, root, tip) in drives {
                    let on = here == Some(l);
                    let (rect, r) = ui.allocate_exact_size(vec2(40.0, 24.0), Sense::click());
                    let p = ui.painter();
                    if on {
                        p.rect_filled(rect, 5, ACCENT_BG());
                    } else if r.hovered() {
                        p.rect_filled(rect, 5, HOVER());
                    }
                    let ir = Rect::from_center_size(rect.left_center() + vec2(13.0, 0.0), vec2(16.0, 16.0));
                    app.icons.paint(ui.painter(), ir, &root, true, true);
                    ui.painter().text(
                        rect.left_center() + vec2(25.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        l.to_string(),
                        egui::FontId::new(12.5, style::semibold()),
                        if on { style::ON_TINT() } else { TEXT() },
                    );
                    let r = r.on_hover_text(tip);
                    if r.clicked() {
                        acts.push(Act::Open(vec![root.clone()]));
                    }
                    if r.middle_clicked() {
                        acts.push(Act::NewTab(root.clone()));
                    }
                    let mut menu = Vec::new();
                    r.context_menu(|ui| {
                        menu_item(ui, &mut menu, icon::ADD, "Open in new tab", Act::NewTab(root.clone()));
                        menu_item(ui, &mut menu, icon::NEW_WINDOW, "Open in new window", Act::NewWindow(root.clone()));
                        menu_item(ui, &mut menu, icon::SPLIT, "Open in other pane", Act::OtherPane(root.clone()));
                        ui.separator();
                        menu_item(ui, &mut menu, icon::INFO, "Properties", Act::Properties(root.clone()));
                    });
                    acts.extend(menu);
                }
            });
        });
}

fn bar_button(ui: &mut egui::Ui, enabled: bool, ic: &str, text: &str, hover: &str) -> egui::Response {
    let label = if text.is_empty() {
        RichText::new(ic).size(15.0)
    } else {
        RichText::new(format!("{ic}  {text}"))
    };
    let b = egui::Button::new(label).frame(false).min_size(vec2(32.0, 30.0));
    ui.add_enabled(enabled, b).on_hover_text(hover)
}

/// `nav`: whether this pane can go back and forward; `own`: the folder has
/// a view of its own.
fn command_bar(v: &View, ui: &mut egui::Ui, prefs: &mut Prefs, acts: &mut Vec<Act>, salt: (usize, usize), nav: (bool, bool), own: bool) {
    egui::Panel::top(("ex_commands", salt))
        .frame(
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(10, 4))
                .stroke(Stroke::NONE),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let sel = v.selected();
                let any = !sel.is_empty();
                let here = !v.dir.is_empty() && v.error.is_none() && !v.is_tag();
                if bar_button(ui, nav.0, icon::BACK, "", "Back (Alt+Left)").clicked() {
                    acts.push(Act::Back);
                }
                if bar_button(ui, nav.1, icon::FORWARD, "", "Forward (Alt+Right)").clicked() {
                    acts.push(Act::Forward);
                }
                if bar_button(ui, true, icon::UP, "", "Up (Alt+Up)").clicked() {
                    acts.push(Act::Up);
                }
                ui.add(egui::Separator::default().vertical().spacing(10.0));
                if bar_button(ui, here, icon::ADD, "New folder", "New folder (Ctrl+Shift+N)").clicked() {
                    acts.push(Act::NewFolder(v.dir.clone()));
                }
                ui.add(egui::Separator::default().vertical().spacing(10.0));
                if bar_button(ui, sel.len() == 1, icon::RENAME, "", "Rename (F2)").clicked() {
                    acts.push(Act::StartRename);
                }
                if bar_button(ui, any, icon::DELETE, "", "Delete (Del); Shift+Del or Shift+click deletes for good").clicked() {
                    acts.push(Act::Delete(sel.clone(), !ui.input(|i| i.modifiers.shift)));
                }
                ui.add(egui::Separator::default().vertical().spacing(10.0));
                ui.menu_button(RichText::new(format!("{}  Sort", icon::SORT)), |ui| {
                    for (c, name) in [
                        (Col::Name, "Name"),
                        (Col::Modified, "Date modified"),
                        (Col::Created, "Date created"),
                        (Col::Type, "Type"),
                        (Col::Size, "Size"),
                        (Col::Tags, "Tags"),
                        (Col::Drive, "Drive"),
                        (Col::Path, "Full path"),
                    ] {
                        if ui.radio(prefs.sort == c, name).clicked() {
                            prefs.sort = c;
                        }
                    }
                    ui.separator();
                    if ui.radio(prefs.ascending, "Ascending").clicked() {
                        prefs.ascending = true;
                    }
                    if ui.radio(!prefs.ascending, "Descending").clicked() {
                        prefs.ascending = false;
                    }
                });
                ui.menu_button(RichText::new(format!("{}  View", icon::EYE)), |ui| {
                    for m in ViewMode::ALL {
                        if ui.radio(prefs.mode == m, m.name()).on_hover_text("Ctrl+mouse wheel steps through these").clicked() {
                            prefs.mode = m;
                        }
                    }
                    ui.separator();
                    ui.menu_button("Columns", |ui| {
                        column_checks(ui, &mut prefs.cols);
                    });
                    ui.checkbox(&mut prefs.show_hidden, "Hidden items");
                    ui.separator();
                    let here = !v.dir.is_empty();
                    if ui
                        .add_enabled(here, egui::Button::new("Use this view for all folders"))
                        .on_hover_text("Layout, sort, columns and hidden items, for every folder not set differently")
                        .clicked()
                    {
                        acts.push(Act::DefaultView(v.dir.clone()));
                    }
                    if ui
                        .add_enabled(here && own, egui::Button::new("Reset this folder's view"))
                        .on_hover_text("Show this folder like every other one")
                        .clicked()
                    {
                        acts.push(Act::ResetView(v.dir.clone()));
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let target = sel.first().cloned().unwrap_or_else(|| v.dir.clone());
                    if bar_button(ui, here, icon::INFO, "", "Properties (Alt+Enter)").clicked() {
                        acts.push(Act::Properties(target));
                    }
                    if bar_button(ui, here, icon::TERMINAL, "", "Open in Terminal").clicked() {
                        acts.push(Act::Terminal(v.dir.clone()));
                    }
                });
            });
        });
}

/// Returns where the bar was drawn, so messages can show at its right end.
fn status_bar(v: &View, ui: &mut egui::Ui, salt: (usize, usize)) -> egui::Rect {
    egui::Panel::bottom(("ex_status", salt))
        .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 4)))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let shown = v.order.len();
                let mut text = count(shown, "item");
                let sel = v.selected_entries();
                if !sel.is_empty() {
                    text.push_str(&format!("   |   {} selected", count(sel.len(), "item")));
                    let files: Vec<_> = sel.iter().filter(|e| !e.dir).collect();
                    if !files.is_empty() {
                        text.push_str(&format!("  {}", human_bytes(files.iter().map(|e| e.size).sum())));
                    }
                }
                if v.found.is_some() {
                    let place = if v.everywhere { "on every drive".to_string() } else { format!("under {}", v.title()) };
                    text.push_str(&format!("   |   Found by Everything {place}"));
                }
                ui.label(RichText::new(text).size(12.0).color(MUTED()));
                if v.loading.is_some() || v.finding.is_some() {
                    super::busy_marker(ui);
                }
            });
        })
        .response
        .rect
}

/// The details view's column widths: Name, then each column shown.
fn col_widths(prefs: Prefs, width: f32) -> (f32, Vec<(Column, f32)>) {
    let v = prefs.view();
    let shown: Vec<(Column, f32)> = Column::ALL.into_iter().filter(|c| prefs.cols & c.bit() != 0).map(|c| (c, f32::from(c.width(&v)))).collect();
    let rest: f32 = shown.iter().map(|c| c.1).sum();
    let name = if v.col_w[0] > 0 { f32::from(v.col_w[0]) } else { (width - rest - 16.0).max(200.0) };
    (name, shown)
}

/// What the header was asked: sort by a column, new column widths (`save`
/// once a resize ends), or other columns shown.
struct Head {
    sort: Option<Col>,
    view: Option<FolderView>,
    save: bool,
    cols: Option<u8>,
}

fn header(ui: &mut egui::Ui, prefs: Prefs, name_w: f32, shown: &[(Column, f32)], salt: (usize, usize)) -> Head {
    let mut out = Head { sort: None, view: None, save: false, cols: None };
    let mut edges: Vec<(f32, Option<Column>, f32)> = Vec::new();
    let mut y = egui::Rangef::NOTHING;
    let cells: Vec<(Option<Column>, f32)> = std::iter::once((None, name_w)).chain(shown.iter().map(|&(c, w)| (Some(c), w))).collect();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for &(c, w) in &cells {
            let (col, label, right) = match c {
                None => (Col::Name, "Name", false),
                Some(c) => (c.sort(), c.label(), c == Column::Size),
            };
            let (rect, r) = ui.allocate_exact_size(vec2(w, 28.0), Sense::click());
            edges.push((rect.right(), c, w));
            y = rect.y_range();
            if r.hovered() {
                ui.painter().rect_filled(rect.shrink(2.0), 4, SURFACE());
            }
            let arrow = if prefs.sort == col {
                if prefs.ascending { icon::UP_SMALL } else { icon::DOWN_SMALL }
            } else {
                ""
            };
            let text = format!("{label}  {arrow}");
            let (pos, align) = if right {
                (rect.right_center() - vec2(10.0, 0.0), egui::Align2::RIGHT_CENTER)
            } else {
                (rect.left_center() + vec2(if c.is_none() { 34.0 } else { 8.0 }, 0.0), egui::Align2::LEFT_CENTER)
            };
            ui.painter().with_clip_rect(rect).text(pos, align, text, egui::FontId::proportional(12.5), MUTED());
            if r.clicked() {
                out.sort = Some(col);
            }
            // Right-click a heading to pick the columns, as in Explorer.
            r.context_menu(|ui| {
                ui.set_min_width(170.0);
                let mut cols = prefs.cols;
                if column_checks(ui, &mut cols) {
                    out.cols = Some(cols);
                }
            });
        }
        // Drag a column's right edge to resize it; double-click resets it.
        // The grips go after every cell so they sit on top of them.
        let last = edges.len();
        for (k, &(x, c, cur)) in edges.iter().enumerate() {
            let grip = Rect::from_x_y_ranges(x - 4.0..=x + 4.0, y);
            let id = egui::Id::unique(("ex_col_grip", c.map_or(0, |c| c.bit()), salt));
            let h = ui.interact(grip, id, Sense::click_and_drag());
            let lit = h.hovered() || h.dragged();
            if lit {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if lit || k + 1 < last {
                ui.painter().line_segment(
                    [egui::pos2(x - 0.5, y.min + 7.0), egui::pos2(x - 0.5, y.max - 7.0)],
                    Stroke::new(1.0, if lit { ACCENT() } else { BORDER() }),
                );
            }
            let mut v = out.view.unwrap_or_else(|| prefs.view());
            let set = |v: &mut FolderView, w: u16| match c {
                None => v.col_w[0] = w,
                Some(c) => c.set_width(v, w),
            };
            if h.double_clicked() {
                set(&mut v, c.map_or(Prefs::COL_W[0], |c| c.default_width()));
                out.view = Some(v);
                out.save = true;
            } else if h.drag_started() {
                // From here on Name keeps its width, so only the dragged edge moves.
                if v.col_w[0] == 0 {
                    v.col_w[0] = name_w.round() as u16;
                    out.view = Some(v);
                }
                ui.ctx().data_mut(|d| d.insert_temp(h.id, cur));
            } else if h.dragged()
                && let Some(start) = ui.ctx().data(|d| d.get_temp::<f32>(h.id))
                && let (Some(from), Some(at)) = ui.input(|i| (i.pointer.press_origin(), i.pointer.interact_pos()))
            {
                let min = if c.is_none() { 120.0 } else { 40.0 };
                set(&mut v, (start + at.x - from.x).clamp(min, 2000.0).round() as u16);
                out.view = Some(v);
            }
            if h.drag_stopped() {
                out.save = true;
            }
        }
    });
    out
}

/// Ctrl+wheel over the folder: the next layout up or down, one step per
/// notch of the wheel.
fn wheel_mode(v: &mut View, ui: &egui::Ui, mode: ViewMode) -> Option<ViewMode> {
    if !ui.rect_contains_pointer(ui.max_rect()) {
        return None;
    }
    let notches: f32 = ui.input(|i| {
        i.events
            .iter()
            .filter_map(|e| match e {
                egui::Event::MouseWheel { unit, delta, modifiers, .. } if modifiers.command => Some(match unit {
                    egui::MouseWheelUnit::Point => delta.y / 50.0,
                    _ => delta.y,
                }),
                _ => None,
            })
            .sum()
    });
    if notches == 0.0 {
        return None;
    }
    v.wheel += notches;
    if v.wheel.abs() < 1.0 {
        return None;
    }
    let bigger = v.wheel > 0.0;
    v.wheel = 0.0;
    let m = mode.step(bigger);
    (m != mode).then_some(m)
}

fn list(v: &mut View, app: &mut App, ui: &mut egui::Ui, acts: &mut Vec<Act>, salt: (usize, usize)) {
    let mut prefs = app.settings.prefs_for(&v.dir);
    if v.found_by_everything() {
        prefs.cols |= cols::PATH;
    }
    if let Some(e) = &v.error {
        ui.add_space(30.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(icon::WARNING).size(28.0).color(MUTED()));
            ui.label(RichText::new(format!("Can't open {}", v.title())).size(15.0));
            ui.label(RichText::new(e).color(MUTED()));
        });
        return;
    }
    let inner = if prefs.mode == ViewMode::Details {
        details(v, app, ui, acts, salt, prefs)
    } else {
        grid(v, app, ui, acts, salt, prefs)
    };
    if v.order.is_empty() && v.loading.is_none() {
        ui.put(
            Rect::from_center_size(inner.center_top() + vec2(0.0, 60.0), vec2(300.0, 30.0)),
            egui::Label::new(
                RichText::new(if !v.filter.is_empty() {
                    "No items match your search."
                } else if v.is_tag() {
                    "Nothing has this tag yet. Drop files or folders here to tag them."
                } else {
                    "This folder is empty."
                })
                .color(MUTED()),
            ),
        );
    }
}

/// The text box renaming `e`, in `at`.
fn rename_box(v: &mut View, ui: &mut egui::Ui, at: Rect, e: &Entry, acts: &mut Vec<Act>, salt: (usize, usize)) {
    let rn = v.rename.as_mut().expect("renaming");
    let id = egui::Id::unique(("ex_rename", &e.path, salt));
    let resp = ui.put(at, egui::TextEdit::singleline(&mut rn.text).id(id).margin(vec2(4.0, 2.0)));
    if !rn.started {
        rn.started = true;
        resp.request_focus();
        // Select the name without its extension, as Explorer does.
        let stem = if e.dir { rn.text.chars().count() } else { rn.text.rfind('.').filter(|&k| k > 0).map_or(rn.text.chars().count(), |k| rn.text[..k].chars().count()) };
        if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
            st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(stem))));
            st.store(ui.ctx(), id);
        }
    } else {
        let esc = ui.input(|i| i.key_pressed(Key::Escape));
        if esc {
            v.rename = None;
        } else if resp.lost_focus() {
            let text = rn.text.clone();
            v.rename = None;
            if text != e.name {
                acts.push(Act::Rename(e.path.clone(), text));
            }
        }
    }
}

/// What every item does with the pointer, in any layout: select, open,
/// drag, take dropped files, its menu.
#[allow(clippy::too_many_arguments)]
fn item_events(v: &mut View, app: &App, ui: &egui::Ui, r: &egui::Response, rect: Rect, i: usize, e: &Entry, acts: &mut Vec<Act>) {
    let selected = v.sel.contains(&e.key);
    if r.clicked() {
        let m = ui.input(|inp| inp.modifiers);
        // Clicked again while it was the only item selected: rename it
        // after a pause, as Explorer does (a double click opens instead).
        let again = selected && v.sel.len() == 1 && v.focus.as_deref() == Some(e.key.as_str()) && m.is_none();
        v.click(i, m);
        let prefs = app.settings.explorer;
        v.rename_at = (again && prefs.rename_click && v.rename.is_none())
            .then(|| (e.key.clone(), Instant::now() + Duration::from_millis(prefs.rename_delay.into())));
    }
    if r.double_clicked() || r.triple_clicked() || r.drag_started() || r.secondary_clicked() {
        v.rename_at = None;
    }
    if r.drag_started() && !selected && v.marquee.is_none() {
        v.set_focus(i, false, false);
        v.scroll_to_focus = false;
    }
    if r.dragged() && v.marquee.is_none() {
        let paths = if v.sel.contains(&e.key) { v.selected() } else { vec![e.path.clone()] };
        r.dnd_set_drag_payload(DragFiles(paths));
    }
    if e.dir {
        let hover = r.dnd_hover_payload::<DragFiles>().is_some_and(|d| !d.0.contains(&e.path));
        if hover {
            ui.painter().rect_stroke(rect, 4, Stroke::new(1.5, ACCENT()), egui::StrokeKind::Inside);
        }
        if let Some(d) = r.dnd_release_payload::<DragFiles>()
            && !d.0.contains(&e.path)
        {
            acts.push(Act::DropInto(d.0.clone(), e.path.clone()));
        }
    }
    if r.secondary_clicked() && !selected {
        v.set_focus(i, false, false);
        v.scroll_to_focus = false;
    }
    if r.double_clicked() {
        acts.push(Act::Open(vec![e.path.clone()]));
    }
    if r.middle_clicked() && e.dir {
        acts.push(Act::NewTab(e.path.clone()));
    }
    let sel_paths = if v.sel.contains(&e.key) { v.selected() } else { vec![e.path.clone()] };
    item_menu(r, e, sel_paths, &v.dir, &app.settings.pins, acts);
}

/// Dropped anywhere in the list but on a folder: into this folder.
fn drop_here(v: &View, ui: &egui::Ui, inner: Rect, acts: &mut Vec<Act>) {
    let released_here = ui.input(|i| i.pointer.any_released() && i.pointer.interact_pos().is_some_and(|p| inner.contains(p)));
    if released_here
        && let Some(d) = egui::DragAndDrop::take_payload::<DragFiles>(ui.ctx())
        && !v.dir.is_empty()
    {
        acts.push(Act::DropInto(d.0.clone(), v.dir.clone()));
    }
}

/// The empty space: click to clear, drag a selection rectangle, right-click
/// for the folder's own menu. `y` turns a screen y into one from the top of
/// the items.
fn background(v: &mut View, ui: &egui::Ui, r: &egui::Response, acts: &mut Vec<Act>, y: impl Fn(f32) -> f32) {
    if r.clicked() && !ui.input(|i| i.modifiers.command) {
        v.sel.clear();
    }
    if r.drag_started()
        && let Some(o) = ui.input(|i| i.pointer.press_origin())
    {
        v.marquee_start(egui::pos2(o.x, y(o.y)), ui.input(|i| i.modifiers));
    }
    background_menu(r, &v.dir, acts);
}

/// Scroll while the selection rectangle is dragged past the top or bottom,
/// faster the further out. `height`: of everything in the list.
fn marquee_scroll(v: &View, ui: &egui::Ui, mut area: egui::ScrollArea, height: f32) -> egui::ScrollArea {
    let pointer = ui.input(|i| i.pointer.latest_pos());
    if v.marquee.is_some()
        && let Some(p) = pointer
        && v.list_rect.is_positive()
    {
        let lr = v.list_rect;
        let past = if p.y < lr.top() { p.y - lr.top() } else if p.y > lr.bottom() { p.y - lr.bottom() } else { 0.0 };
        if past != 0.0 {
            let max = (height - lr.height()).max(0.0);
            area = area.vertical_scroll_offset((v.scroll_y + past.clamp(-60.0, 60.0) * 0.4).clamp(0.0, max));
            ui.ctx().request_repaint();
        }
    }
    area
}

/// Draw the selection rectangle from its start to the pointer.
fn paint_marquee(v: &View, ui: &egui::Ui, inner: Rect, p: egui::Pos2) {
    let m = v.marquee.as_ref().expect("marquee");
    let a = egui::pos2(m.start.x, m.start.y + inner.top() - v.scroll_y);
    let b = egui::pos2(p.x.clamp(inner.left(), inner.right()), p.y);
    let shown = Rect::from_two_pos(a, b);
    let paint = ui.painter().with_clip_rect(inner);
    paint.rect_filled(shown, 0, ACCENT().gamma_multiply(0.15));
    paint.rect_stroke(shown, 0, Stroke::new(1.0, ACCENT()), egui::StrokeKind::Inside);
    ui.ctx().request_repaint();
}

/// The details view: a row per item, with columns. Returns the list's area.
fn details(v: &mut View, app: &mut App, ui: &mut egui::Ui, acts: &mut Vec<Act>, salt: (usize, usize), prefs: Prefs) -> Rect {
    let row_h = prefs.row_height();
    let (name_w, shown) = col_widths(prefs, ui.available_width());
    let head = header(ui, prefs, name_w, &shown, salt);
    // Keep the Full path column shown for Everything's results out of the
    // folder's saved view.
    let saved_path = app.settings.prefs_for(&v.dir).cols & cols::PATH;
    if let Some(mut fv) = head.view {
        fv.cols = (fv.cols & !cols::PATH) | saved_path;
        app.settings.set_view(&v.dir, fv);
    }
    if let Some(c) = head.cols {
        let mut p = app.settings.prefs_for(&v.dir).view();
        p.cols = if v.found_by_everything() { (c & !cols::PATH) | saved_path } else { c };
        app.settings.set_view(&v.dir, p);
        app.save_settings();
    }
    if head.save {
        app.save_settings();
    }
    if let Some(c) = head.sort {
        let mut p = app.settings.prefs_for(&v.dir).view();
        if p.sort == c {
            p.ascending = !p.ascending;
        } else {
            p.sort = c;
            p.ascending = c == Col::Name || c == Col::Type;
        }
        app.settings.set_view(&v.dir, p);
        app.save_settings();
    }
    ui.painter().hline(ui.min_rect().x_range(), ui.cursor().top(), Stroke::new(1.0, BORDER()));

    let n = v.order.len();
    v.cols = 1;
    v.page = ((v.list_rect.height() / row_h) as usize).max(1);
    let scroll_to = v.scroll_to_focus.then(|| v.focus_index()).flatten();
    v.scroll_to_focus = false;
    let mut area = marquee_scroll(v, ui, egui::ScrollArea::vertical().auto_shrink([false, false]), n as f32 * row_h);
    let pointer = ui.input(|i| i.pointer.latest_pos());
    if let Some(i) = scroll_to {
        // Keep the focused row on screen, as Explorer does when keys move it.
        let top = i as f32 * row_h;
        let view_h = ui.available_height();
        let cur = v.scroll_y;
        let off = if top < cur { top } else if top + row_h > cur + view_h { top + row_h - view_h } else { cur };
        area = area.vertical_scroll_offset(off.max(0.0));
    }
    // show_rows spaces rows by the height plus item spacing: no spacing.
    ui.spacing_mut().item_spacing.y = 0.0;
    let out = area.show_rows(ui, row_h, n, |ui, range| {
        v.seen = range.clone();
        for i in range {
            let e = v.row(i).clone();
            let item_tags = tags::read(|t| t.of(&e.path).into_iter().cloned().collect::<Vec<_>>());
            let selected = v.sel.contains(&e.key);
            let marquee = v.marquee.is_some();
            let focused = v.focus.as_deref() == Some(e.key.as_str());
            let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click_and_drag());
            let p = ui.painter();
            let bg = rect.shrink2(vec2(0.0, 1.0));
            if selected {
                p.rect_filled(bg, 4, ACCENT_BG());
            } else if r.hovered() && !marquee {
                p.rect_filled(bg, 4, HOVER().gamma_multiply(0.6));
            }
            if focused && v.sel.len() > 1 {
                p.rect_stroke(bg, 4, Stroke::new(1.0, ACCENT().gamma_multiply(0.7)), egui::StrokeKind::Inside);
            }
            let dim = e.hidden || app.cut.contains(&e.path.to_lowercase());
            let icon_rect = Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), vec2(ICON, ICON));
            app.icons.paint(p, icon_rect, &e.path, e.dir, false);
            if dim {
                p.rect_filled(icon_rect, 0, style::BG().gamma_multiply(0.5));
            }
            let text_col = if dim { MUTED() } else { TEXT() };
            if v.rename.as_ref().is_some_and(|rn| rn.path == e.path) {
                let edit_h = (row_h - 6.0).max(20.0);
                let edit_rect = Rect::from_min_size(rect.left_top() + vec2(32.0, (row_h - edit_h) / 2.0), vec2(name_w - 40.0, edit_h));
                rename_box(v, ui, edit_rect, &e, acts, salt);
            } else {
                let name_rect = Rect::from_min_max(rect.left_top() + vec2(34.0, 0.0), egui::pos2(rect.left() + name_w - 8.0, rect.bottom()));
                // Without the Tags column, a dot per tag after the name.
                let dots = if prefs.cols & cols::TAGS == 0 && !item_tags.is_empty() { item_tags.len().min(6) as f32 * 11.0 + 6.0 } else { 0.0 };
                let galley = elided(ui.painter(), &e.name, egui::FontId::proportional(13.0), text_col, (name_rect.width() - dots).max(20.0));
                let p = ui.painter().with_clip_rect(name_rect);
                let gw = galley.size().x;
                p.galley(egui::pos2(name_rect.left(), rect.center().y - galley.size().y / 2.0), galley, text_col);
                if dots > 0.0 {
                    tags::paint_dots(&p, egui::pos2(name_rect.left() + gw + 8.0, rect.center().y), &item_tags);
                }
            }
            let type_name = if prefs.cols & cols::TYPE != 0 { app.icons.type_name(&e.name, e.dir).to_string() } else { String::new() };
            let p = ui.painter();
            let mut x = rect.left() + name_w;
            let cell = |x: f32, s: String, right: bool, w: f32, c: egui::Color32| {
                let g = elided(p, &s, egui::FontId::proportional(12.5), c, (w - 18.0).max(0.0));
                let left = if right { x + w - 10.0 - g.size().x } else { x + 8.0 };
                p.with_clip_rect(Rect::from_min_size(egui::pos2(x, rect.top()), vec2(w, row_h)))
                    .galley(egui::pos2(left, rect.center().y - g.size().y / 2.0), g, c);
            };
            for &(c, w) in &shown {
                match c {
                    Column::Modified => cell(x, short_date(e.modified), false, w, MUTED()),
                    Column::Created => cell(x, short_date(e.created), false, w, MUTED()),
                    Column::Type => cell(x, type_name.clone(), false, w, MUTED()),
                    Column::Size if !e.dir => cell(x, explorer_size(e.size), true, w, MUTED()),
                    // A folder's total (from Everything, or scanned), coloured
                    // by how big it is.
                    Column::Size => {
                        if let Some(b) = super::sizes::bytes(&e.path) {
                            cell(x, explorer_size(b), true, w, super::sizes::color(b));
                        }
                    }
                    Column::Tags => tags::paint_pills(p, Rect::from_min_size(egui::pos2(x, rect.top()), vec2(w, row_h)), &item_tags),
                    Column::Drive => match drive_letter(&e.path) {
                        Some(l) => {
                            // A dot in the drive's colour (as on pinned folders' badges).
                            let [r, g, b] = app.settings.drive_color(l);
                            if w > 30.0 {
                                p.circle_filled(egui::pos2(x + 13.0, rect.center().y), 4.0, egui::Color32::from_rgb(r, g, b));
                            }
                            cell(x + 12.0, format!("{l}:"), false, w - 12.0, MUTED());
                        }
                        None => cell(x, "Network".into(), false, w, MUTED()),
                    },
                    Column::Path => cell(x, e.path.clone(), false, w, MUTED()),
                }
                x += w;
            }

            // Dragged from past the names (the other columns), as in
            // Explorer: a selection rectangle instead of moving files.
            let origin = ui.input(|inp| inp.pointer.press_origin());
            if r.drag_started()
                && let Some(o) = origin
                && o.x >= rect.left() + name_w
            {
                v.marquee_start(egui::pos2(o.x, o.y - rect.top() + i as f32 * row_h), ui.input(|inp| inp.modifiers));
            }
            item_events(v, app, ui, &r, rect.shrink2(vec2(0.0, 1.0)), i, &e, acts);
        }
    });
    v.scroll_y = out.state.clamped_offset().y;
    v.list_rect = out.inner_rect;
    drop_here(v, ui, out.inner_rect, acts);
    // The empty space below the rows.
    let rest = Rect::from_min_max(egui::pos2(out.inner_rect.left(), out.inner_rect.top() + (n as f32 * row_h - out.state.clamped_offset().y).max(0.0)), out.inner_rect.max);
    if rest.height() > 4.0 {
        let r = ui.interact(rest, egui::Id::unique(("ex_background", salt)), Sense::click_and_drag());
        let (top, sy) = (out.inner_rect.top(), v.scroll_y);
        background(v, ui, &r, acts, |y| y - top + sy);
    }
    if v.marquee.is_some() {
        if !ui.input(|i| i.pointer.primary_down()) {
            v.marquee = None;
        } else if let Some(p) = pointer {
            let inner = out.inner_rect;
            let y = p.y.clamp(inner.top(), inner.bottom()) - inner.top() + v.scroll_y;
            v.marquee_to(y.clamp(0.0, (n as f32 * row_h).max(0.0) + row_h), row_h);
            paint_marquee(v, ui, inner, p);
        }
    }
    out.inner_rect
}

/// A name laid out on one line no wider than `max_w`: when it does not
/// fit, its start, three dots and its last three letters ("Quarterly-rep...ort").
fn elided(p: &egui::Painter, text: &str, font: egui::FontId, color: egui::Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    let g = p.layout_no_wrap(text.to_string(), font.clone(), color);
    if g.size().x <= max_w {
        return g;
    }
    let chars: Vec<char> = text.chars().collect();
    let tail: String = chars[chars.len().saturating_sub(3)..].iter().collect();
    let head_max = chars.len().saturating_sub(3);
    let make = |k: usize| format!("{}...{tail}", chars[..k].iter().collect::<String>().trim_end());
    // The longest start that still fits.
    let (mut lo, mut hi) = (0, head_max);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if p.layout_no_wrap(make(mid), font.clone(), color).size().x <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    p.layout_no_wrap(make(lo), font, color)
}

/// Each layout's cell size and icon size.
fn cell_size(mode: ViewMode, row_h: f32) -> (egui::Vec2, f32) {
    match mode {
        ViewMode::Details | ViewMode::List => (vec2(260.0, row_h), ICON),
        ViewMode::Tiles => (vec2(300.0, 72.0), 48.0),
        ViewMode::MediumIcons => (vec2(108.0, 104.0), 48.0),
        ViewMode::LargeIcons => (vec2(148.0, 152.0), 96.0),
        ViewMode::ExtraLargeIcons => (vec2(284.0, 312.0), 256.0),
    }
}

/// Every layout but details: the items in a grid of cells, left to right
/// then down. Returns the list's area.
fn grid(v: &mut View, app: &mut App, ui: &mut egui::Ui, acts: &mut Vec<Act>, salt: (usize, usize), prefs: Prefs) -> Rect {
    let mode = prefs.mode;
    let (cell, icon_s) = cell_size(mode, prefs.row_height());
    ui.add_space(4.0);
    let n = v.order.len();
    let width = ui.available_width() - 12.0;
    let cols = ((width / cell.x).floor() as usize).max(1);
    let rows = n.div_ceil(cols);
    v.cols = cols;
    v.page = ((v.list_rect.height() / cell.y) as usize).max(1) * cols;
    let scroll_to = v.scroll_to_focus.then(|| v.focus_index()).flatten();
    v.scroll_to_focus = false;
    let mut area = marquee_scroll(v, ui, egui::ScrollArea::vertical().auto_shrink([false, false]), rows as f32 * cell.y);
    if let Some(i) = scroll_to {
        let top = (i / cols) as f32 * cell.y;
        let view_h = ui.available_height();
        let cur = v.scroll_y;
        let off = if top < cur { top } else if top + cell.y > cur + view_h { top + cell.y - view_h } else { cur };
        area = area.vertical_scroll_offset(off.max(0.0));
    }
    let pointer = ui.input(|i| i.pointer.latest_pos());
    let out = area.show_viewport(ui, |ui, vp| {
        let full_h = (rows as f32 * cell.y).max(vp.height());
        let (full, _) = ui.allocate_exact_size(vec2(ui.available_width(), full_h), Sense::hover());
        let origin = full.min;
        // The empty space first, so the items on top of it get their own
        // clicks.
        let seen = Rect::from_min_size(origin + vp.min.to_vec2(), vp.size());
        let bg = ui.interact(seen, egui::Id::unique(("ex_background", salt)), Sense::click_and_drag());
        let first = (vp.min.y / cell.y).floor().max(0.0) as usize;
        let last = ((vp.max.y / cell.y).ceil() as usize).min(rows);
        v.seen = (first * cols).min(n)..(last * cols).min(n);
        for row in first..last {
            for c in 0..cols {
                let i = row * cols + c;
                if i >= n {
                    break;
                }
                let rect = Rect::from_min_size(origin + vec2(c as f32 * cell.x, row as f32 * cell.y), cell).shrink(2.0);
                let e = v.row(i).clone();
                let r = ui.interact(rect, egui::Id::unique(("ex_cell", &e.key, salt)), Sense::click_and_drag());
                grid_item(v, app, ui, &r, rect, mode, icon_s, &e, acts, salt);
                item_events(v, app, ui, &r, rect, i, &e, acts);
            }
        }
        bg
    });
    v.scroll_y = out.state.clamped_offset().y;
    v.list_rect = out.inner_rect;
    let inner = out.inner_rect;
    drop_here(v, ui, inner, acts);
    let (top, sy) = (inner.top(), v.scroll_y);
    background(v, ui, &out.inner, acts, |y| y - top + sy);
    if v.marquee.is_some() {
        if !ui.input(|i| i.pointer.primary_down()) {
            v.marquee = None;
        } else if let Some(p) = pointer {
            let y = p.y.clamp(inner.top(), inner.bottom()) - inner.top() + v.scroll_y;
            let x = p.x.clamp(inner.left(), inner.right());
            let m = v.marquee.as_ref().expect("marquee");
            let (x0, x1) = (m.start.x.min(x) - inner.left(), m.start.x.max(x) - inner.left());
            let (y0, y1) = (m.start.y.min(y), m.start.y.max(y));
            v.marquee_cells([x0, y0, x1, y1], cell, cols);
            paint_marquee(v, ui, inner, p);
        }
    }
    inner
}

/// One item of the grid: its icon and name (and, as tiles, its type and size).
#[allow(clippy::too_many_arguments)]
fn grid_item(v: &mut View, app: &mut App, ui: &mut egui::Ui, r: &egui::Response, rect: Rect, mode: ViewMode, icon_s: f32, e: &Entry, acts: &mut Vec<Act>, salt: (usize, usize)) {
    let selected = v.sel.contains(&e.key);
    let p = ui.painter().clone();
    if selected {
        p.rect_filled(rect, 4, ACCENT_BG());
    } else if r.hovered() && v.marquee.is_none() {
        p.rect_filled(rect, 4, HOVER().gamma_multiply(0.6));
    }
    if v.focus.as_deref() == Some(e.key.as_str()) && v.sel.len() > 1 {
        p.rect_stroke(rect, 4, Stroke::new(1.0, ACCENT().gamma_multiply(0.7)), egui::StrokeKind::Inside);
    }
    let dim = e.hidden || app.cut.contains(&e.path.to_lowercase());
    let text_col = if dim { MUTED() } else { TEXT() };
    let item_tags = tags::read(|t| t.of(&e.path).into_iter().cloned().collect::<Vec<_>>());
    if !item_tags.is_empty() {
        let w = item_tags.len().min(6) as f32 * 11.0 - 3.0;
        tags::paint_dots(&p, egui::pos2(rect.right() - 6.0 - w, rect.top() + 8.0), &item_tags);
    }
    let renaming = v.rename.as_ref().is_some_and(|rn| rn.path == e.path);
    let side = matches!(mode, ViewMode::List | ViewMode::Tiles);
    let icon_rect = if side {
        Rect::from_center_size(rect.left_center() + vec2(8.0 + icon_s / 2.0, 0.0), vec2(icon_s, icon_s))
    } else {
        let s = icon_s.min(rect.width() - 8.0);
        Rect::from_center_size(egui::pos2(rect.center().x, rect.top() + 6.0 + s / 2.0), vec2(s, s))
    };
    // The icon views show files' thumbnails; the type icon until it is
    // ready, or if there is none.
    let thumb = !side && !e.dir && app.thumbs.paint(&p, icon_rect, &e.path, e.modified, e.size);
    if !thumb {
        app.icons.paint(&p, icon_rect, &e.path, e.dir, false);
    }
    if dim {
        p.rect_filled(icon_rect, 0, style::BG().gamma_multiply(0.5));
    }
    let font = egui::FontId::proportional(if mode == ViewMode::List { 13.0 } else { 12.5 });
    if side {
        let tx = icon_rect.right() + 10.0;
        let text_rect = Rect::from_min_max(egui::pos2(tx, rect.top()), egui::pos2(rect.right() - 6.0, rect.bottom()));
        if renaming {
            let edit = Rect::from_min_size(egui::pos2(tx - 4.0, rect.center().y - 12.0), vec2(text_rect.width() + 4.0, 24.0));
            rename_box(v, ui, edit, e, acts, salt);
            return;
        }
        let clip = p.with_clip_rect(text_rect);
        if mode == ViewMode::List {
            let g = elided(&p, &e.name, font, text_col, text_rect.width());
            clip.galley(egui::pos2(tx, rect.center().y - g.size().y / 2.0), g, text_col);
        } else {
            let mut lines = vec![(e.name.clone(), text_col, 13.0)];
            lines.push((app.icons.type_name(&e.name, e.dir).to_string(), MUTED(), 12.0));
            if !e.dir {
                lines.push((explorer_size(e.size), MUTED(), 12.0));
            }
            let gs: Vec<_> = lines.into_iter().map(|(t, c, s)| (elided(&p, &t, egui::FontId::proportional(s), c, text_rect.width()), c)).collect();
            let total: f32 = gs.iter().map(|g| g.0.size().y).sum();
            let mut y = rect.center().y - total / 2.0;
            for (g, c) in gs {
                let h = g.size().y;
                clip.galley(egui::pos2(tx, y), g, c);
                y += h;
            }
        }
        return;
    }
    let text_top = icon_rect.bottom() + 6.0;
    let text_rect = Rect::from_min_max(egui::pos2(rect.left() + 4.0, text_top), egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0));
    if renaming {
        let edit = Rect::from_min_size(egui::pos2(rect.left() + 2.0, text_top - 2.0), vec2(rect.width() - 4.0, 24.0));
        rename_box(v, ui, edit, e, acts, salt);
        return;
    }
    // Up to two lines, centred, cut short with an ellipsis.
    let mut job = egui::text::LayoutJob::simple(e.name.clone(), font, text_col, text_rect.width());
    job.wrap.max_rows = 2;
    job.wrap.break_anywhere = true;
    job.halign = egui::Align::Center;
    let g = p.layout_job(job);
    p.with_clip_rect(text_rect).galley(egui::pos2(text_rect.center().x, text_top), g, text_col);
}

pub(super) fn menu_item(ui: &mut egui::Ui, acts: &mut Vec<Act>, ic: &str, text: &str, a: Act) {
    if ui.button(format!("{ic}   {text}")).clicked() {
        acts.push(a);
        ui.close();
    }
}

/// "Delete" in a right-click menu: to the recycle bin, or gone for good
/// when Shift is held as it is clicked.
pub(super) fn delete_item(ui: &mut egui::Ui, acts: &mut Vec<Act>, paths: Vec<String>) {
    let r = ui.button(format!("{}   Delete", icon::DELETE)).on_hover_text("Shift+click deletes for good, skipping the Recycle Bin");
    if r.clicked() {
        acts.push(Act::Delete(paths, !ui.input(|i| i.modifiers.shift)));
        ui.close();
    }
}

/// Shift+right-click: Windows' own menu straight away, as in Explorer,
/// instead of ours.
pub(super) fn shift_right_click(r: &egui::Response) -> bool {
    r.secondary_clicked() && r.ctx.input(|i| i.modifiers.shift)
}

fn item_menu(r: &egui::Response, e: &Entry, sel: Vec<String>, dir: &str, pins: &[String], acts: &mut Vec<Act>) {
    if shift_right_click(r) {
        acts.push(Act::ShellMenu(sel));
        return;
    }
    let tag = tags::view_id(dir);
    r.context_menu(|ui| {
        ui.set_min_width(220.0);
        menu_item(ui, acts, icon::OPEN_FOLDER, "Open", Act::Open(sel.clone()));
        if tag.is_some() {
            menu_item(ui, acts, icon::FOLDER, "Open file location", Act::Locate(e.path.clone()));
        }
        if e.dir {
            menu_item(ui, acts, icon::ADD, "Open in new tab", Act::NewTab(e.path.clone()));
            menu_item(ui, acts, icon::NEW_WINDOW, "Open in new window", Act::NewWindow(e.path.clone()));
            menu_item(ui, acts, icon::SPLIT, "Open in other pane", Act::OtherPane(e.path.clone()));
        } else {
            menu_item(ui, acts, icon::OPEN_WITH, "Open with...", Act::OpenWith(e.path.clone()));
        }
        ui.separator();
        menu_item(ui, acts, icon::CUT, "Cut", Act::Clip(sel.clone(), true));
        menu_item(ui, acts, icon::COPY, "Copy", Act::Clip(sel.clone(), false));
        if e.dir {
            menu_item(ui, acts, icon::PASTE, "Paste into folder", Act::Paste(e.path.clone()));
        }
        menu_item(ui, acts, icon::LINK, "Copy as path", Act::CopyPath(sel.clone()));
        ui.separator();
        menu_item(ui, acts, icon::RENAME, "Rename", Act::StartRename);
        delete_item(ui, acts, sel.clone());
        if e.dir {
            ui.separator();
            if pins.iter().any(|p| p.eq_ignore_ascii_case(&e.path)) {
                menu_item(ui, acts, icon::UNPIN, "Unpin from sidebar", Act::Unpin(e.path.clone()));
            } else {
                menu_item(ui, acts, icon::PIN, "Pin to sidebar", Act::Pin(e.path.clone()));
            }
            menu_item(ui, acts, icon::TERMINAL, "Open in Terminal", Act::Terminal(e.path.clone()));
        }
        ui.separator();
        tags::menu(ui, &sel, acts);
        if let Some(id) = tag {
            menu_item(ui, acts, icon::CLOSE, "Remove from this tag", Act::Tag(sel.clone(), id, false));
        }
        ui.menu_button(format!("{}   Backup", icon::SHIELD), |ui| {
            let parent = Path::new(&e.path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let folder = if e.dir { e.path.clone() } else if tag.is_some() { parent } else { dir.to_string() };
            menu_item(ui, acts, icon::DRIVE, "Show in Backup commander", Act::Commander(folder));
            if e.dir {
                menu_item(ui, acts, icon::LAYERS, "Map this folder", Act::Path(e.path.clone(), PathAct::Map));
                menu_item(ui, acts, icon::RULER, "Scan folder sizes here", Act::Path(e.path.clone(), PathAct::Sizes));
            }
            menu_item(ui, acts, icon::BLOCK, "Leave out of every backup", Act::Path(e.path.clone(), PathAct::Skip));
        });
        menu_item(ui, acts, icon::INFO, "Properties", Act::Properties(e.path.clone()));
        ui.separator();
        menu_item(ui, acts, icon::MORE, "More options", Act::ShellMenu(sel.clone()));
    });
}

fn background_menu(r: &egui::Response, dir: &str, acts: &mut Vec<Act>) {
    if let Some(id) = tags::view_id(dir) {
        r.context_menu(|ui| {
            ui.set_min_width(200.0);
            menu_item(ui, acts, icon::PASTE, "Tag the copied files", Act::Paste(dir.to_string()));
            menu_item(ui, acts, icon::REFRESH, "Refresh", Act::Refresh);
            ui.separator();
            menu_item(ui, acts, icon::SETTINGS, "Tag settings", Act::TagSettings);
            let _ = id;
        });
        return;
    }
    if shift_right_click(r) {
        acts.push(Act::ShellBackground(dir.to_string()));
        return;
    }
    r.context_menu(|ui| {
        ui.set_min_width(200.0);
        menu_item(ui, acts, icon::ADD, "New folder", Act::NewFolder(dir.to_string()));
        menu_item(ui, acts, icon::PASTE, "Paste", Act::Paste(dir.to_string()));
        menu_item(ui, acts, icon::REFRESH, "Refresh", Act::Refresh);
        ui.separator();
        menu_item(ui, acts, icon::TERMINAL, "Open in Terminal", Act::Terminal(dir.to_string()));
        menu_item(ui, acts, icon::LINK, "Copy as path", Act::CopyPath(vec![dir.to_string()]));
        menu_item(ui, acts, icon::INFO, "Properties", Act::Properties(dir.to_string()));
        ui.separator();
        menu_item(ui, acts, icon::MORE, "More options", Act::ShellBackground(dir.to_string()));
    });
}

/// The drive letter a path is on; `None` for a network path.
pub(super) fn drive_letter(path: &str) -> Option<char> {
    let mut c = path.chars();
    match (c.next(), c.next()) {
        (Some(l), Some(':')) if l.is_ascii_alphabetic() => Some(l.to_ascii_uppercase()),
        _ => None,
    }
}

/// Sizes as Explorer shows them: whole kilobytes, at least 1 KB.
fn explorer_size(n: u64) -> String {
    if n == 0 {
        return "0 KB".into();
    }
    let kb = n.div_ceil(1024);
    let s = kb.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{out} KB")
}

fn short_date(t: u64) -> String {
    if t == 0 {
        return String::new();
    }
    // "05/12/2026 14:03:11" without the seconds.
    let s = btu_core::time::date(t);
    s.get(..16).unwrap_or(&s).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_like_explorer() {
        let mut v = vec!["file10.txt", "File2.txt", "file1.txt", "a", "B"];
        v.sort_by(|a, b| natural(a, b));
        assert_eq!(v, ["a", "B", "file1.txt", "File2.txt", "file10.txt"]);
        assert_eq!(natural("x02", "x2"), Cmp::Equal);
    }

    /// The quick ASCII order is the same as the general one.
    #[test]
    fn ascii_order_matches() {
        let parts = ["", "a", "B", "0", "00", "007", "7", "10", "9", "_", " ", ".", "Z9", "z09x", "file", "File"];
        let mut names = Vec::new();
        for a in parts {
            for b in parts {
                for c in ["", "1", "x"] {
                    names.push(format!("{a}{b}{c}"));
                }
            }
        }
        for x in &names {
            for y in &names {
                assert_eq!(natural_ascii(x.as_bytes(), y.as_bytes()), natural_chars(x, y), "{x:?} {y:?}");
            }
        }
    }

    #[test]
    fn drives_and_trailing_slashes() {
        assert_eq!(norm_dir("C:"), "C:\\");
        assert_eq!(norm_dir("C:\\"), "C:\\");
        assert_eq!(norm_dir("C:\\Users\\"), "C:\\Users");
        assert_eq!(norm_dir("\"D:\\x\""), "D:\\x");
        assert_eq!(norm_dir("D:\\x\\Mazda \\"), "D:\\x\\Mazda ");
    }

    #[test]
    fn drops_follow_explorer_rules() {
        let none = egui::Modifiers::NONE;
        let ctrl = egui::Modifiers { ctrl: true, command: true, ..none };
        let f = vec!["C:\\a\\x.txt".to_string()];
        assert_eq!(drop_op(&f, "C:\\b", none), Some(Op::Move));
        assert_eq!(drop_op(&f, "D:\\b", none), Some(Op::Copy));
        assert_eq!(drop_op(&f, "C:\\b", ctrl), Some(Op::Copy));
        assert_eq!(drop_op(&f, "C:\\a", none), None, "already there");
        let d = vec!["C:\\a".to_string()];
        assert_eq!(drop_op(&d, "C:\\a\\sub", none), None, "into itself");
    }

    #[test]
    fn sizes_in_whole_kilobytes() {
        assert_eq!(explorer_size(0), "0 KB");
        assert_eq!(explorer_size(1), "1 KB");
        assert_eq!(explorer_size(1024 * 1500), "1,500 KB");
    }

    /// The focused item's name.
    fn focused(v: &View) -> Option<&str> {
        v.focus_index().map(|i| v.row(i).name.as_str())
    }

    #[test]
    fn reads_a_folder_and_selects_by_keys() {
        let dir = std::env::temp_dir().join(format!("btu-ex-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for f in ["b.txt", "a.txt", "c10.txt", "c9.txt"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let mut v = View::at(&dir.to_string_lossy());
        v.entries = read(&v.dir).unwrap();
        v.sort(Prefs::default());
        let names: Vec<_> = (0..v.order.len()).map(|i| v.row(i).name.clone()).collect();
        assert_eq!(names, ["sub", "a.txt", "b.txt", "c9.txt", "c10.txt"]);
        v.set_focus(1, false, false);
        v.set_focus(3, true, false);
        assert_eq!(v.selected().len(), 3);
        v.set_focus(0, false, false);
        v.type_ahead("c");
        assert_eq!(focused(&v), Some("c9.txt"));
        v.type_ahead("1");
        assert_eq!(focused(&v), Some("c10.txt"));

        // A selection rectangle from the middle of row 1 up into row 0,
        // then down into row 3; Ctrl keeps what was selected.
        v.marquee_start(egui::pos2(500.0, 30.0), egui::Modifiers::NONE);
        v.marquee_to(5.0, 20.0);
        assert_eq!(v.selected().len(), 2);
        assert_eq!(focused(&v), Some("sub"));
        v.marquee_to(61.0, 20.0);
        assert_eq!(v.selected().len(), 3);
        assert_eq!(focused(&v), Some("c9.txt"));
        v.marquee = None;
        v.marquee_start(egui::pos2(500.0, 90.0), egui::Modifiers::COMMAND);
        v.marquee_to(85.0, 20.0);
        assert_eq!(v.selected().len(), 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_slow_second_click_renames_only_what_is_still_selected() {
        let dir = std::env::temp_dir().join(format!("btu-ex-slow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["a.txt", "b.txt"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let ctx = egui::Context::default();
        let mut v = View::at(&dir.to_string_lossy());
        v.entries = read(&v.dir).unwrap();
        v.sort(Prefs::default());
        v.set_focus(0, false, false);
        let key = v.row(0).key.clone();
        // Not yet due: nothing happens.
        v.rename_at = Some((key.clone(), Instant::now() + Duration::from_secs(60)));
        v.slow_rename(&ctx);
        assert!(v.rename.is_none() && v.rename_at.is_some());
        // Due, but another item was picked since: dropped.
        v.rename_at = Some((key.clone(), Instant::now()));
        v.set_focus(1, false, false);
        v.slow_rename(&ctx);
        assert!(v.rename.is_none() && v.rename_at.is_none());
        // Due and still the only one selected: its name opens for editing.
        v.set_focus(0, false, false);
        v.rename_at = Some((key, Instant::now()));
        v.slow_rename(&ctx);
        assert_eq!(v.rename.as_ref().map(|r| r.text.as_str()), Some("a.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_deleted_while_shown_does_not_crash_the_poller() {
        let dir = std::env::temp_dir().join(format!("btu-ex-poll-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let ctx = egui::Context::default();
        let mut v = View::at(&dir.to_string_lossy());
        v.entries = read(&v.dir).unwrap();
        v.sort(Prefs::default());
        v.seen = 0..3;
        v.poll_shown(&ctx, true, true);
        // Deleted elsewhere: the folder is read again, one entry shorter,
        // and not sorted yet when the poller next looks.
        std::fs::remove_file(dir.join("c.txt")).unwrap();
        v.entries = read(&v.dir).unwrap();
        v.shown = None;
        v.poll_shown(&ctx, true, true);
        v.sort(Prefs::default());
        v.poll_shown(&ctx, true, true);
        assert_eq!(v.order.len(), 2);
        v.poller = None;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Wait for the view's read to come in.
    fn settle(v: &mut View, ctx: &egui::Context) {
        let t = Instant::now();
        while v.loading.is_some() || v.shown.is_none() {
            assert!(t.elapsed().as_secs() < 10, "read never finished");
            v.poll(ctx, Prefs::default());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_deleted_folder_goes_up_instead_of_looping() {
        let base = std::env::temp_dir().join(format!("btu-ex-gone-{}", std::process::id()));
        let gone = base.join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(gone.join("f.txt"), "x").unwrap();
        let ctx = egui::Context::default();
        let mut v = View::at(&gone.to_string_lossy());
        settle(&mut v, &ctx);
        assert!(v.error.is_none() && v.watch.is_some());

        std::fs::remove_dir_all(&gone).unwrap();
        let t = Instant::now();
        while !v.dir.eq_ignore_ascii_case(&base.to_string_lossy()) {
            assert!(t.elapsed().as_secs() < 10, "never left the deleted folder");
            v.poll(&ctx, Prefs::default());
            std::thread::sleep(Duration::from_millis(20));
        }
        settle(&mut v, &ctx);
        assert!(v.error.is_none());
        assert_eq!(v.changed.as_deref().map(str::to_lowercase), Some(base.to_string_lossy().to_lowercase()));

        // A folder that can't be read at all shows its error and isn't
        // watched, so nothing reads it again and again.
        let mut w = View::at(&base.join("never").to_string_lossy());
        settle(&mut w, &ctx);
        assert!(w.error.is_some() && w.watch.is_none() && w.reread_at.is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_file_being_written_shows_its_size_as_it_grows() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("btu-ex-grow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("grows.bin");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&[0u8; 10]).unwrap();
        f.flush().unwrap();
        let ctx = egui::Context::default();
        let mut v = View::at(&dir.to_string_lossy());
        settle(&mut v, &ctx);
        // The watch starts on the frame after the first read; the row is
        // on screen.
        v.seen = 0..1;
        v.poll(&ctx, Prefs::default());
        assert!(v.watch.is_some());
        // Still open: the folder's own listing may not know yet.
        f.write_all(&[0u8; 5000]).unwrap();
        f.flush().unwrap();
        let t = Instant::now();
        while v.entries.iter().find(|e| e.name == "grows.bin").map(|e| e.size) != Some(5010) {
            assert!(t.elapsed().as_secs() < 10, "size never updated");
            v.poll(&ctx, Prefs::default());
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(f);
        drop(v);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! The window: dashboard, jobs, restore, PC map, cleanup and log, drawn with
//! egui inside the same executable as the command line.

mod api;
mod archive_view;
mod backups;
mod calendar;
mod chrome;
mod clean;
mod commander;
mod details;
mod disks;
mod dropfiles;
mod editor;
mod explorer;
mod files;
mod folder_dialog;
mod history_view;
mod icons;
mod map;
mod menu;
mod picker;
mod prefs;
mod raster;
mod recovery;
mod restore;
mod rules;
mod schedule;
mod sizer;
mod sizes;
mod skip;
mod skiplist;
mod soft;
mod style;
mod tags;
mod thumbs;
mod tree;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btu_core::Snapshot;
use btu_core::time;
use btu_jobs::{Config, Job, RunRecord, Schedule, State, Store, TypeStat, runner};
use btu_scan::map::{Node, ScanProgress};
use btu_scan::{drives, human_bytes};

use crate::service;
use egui::{self, Color32, Margin, RichText, Sense, Stroke};

pub use picker::Target as PickTarget;
use style::{ACCENT, ACCENT_BG, AMBER, GREEN, MUTED, RED, SURFACE, icon};

/// Window size when the screen can't be measured, and the smallest it can
/// be made. Laid out for 1920x1080 and larger screens; the first run fills
/// most of the screen (`soft::first_place`), later runs open where it was.
pub const DEFAULT_SIZE: [f32; 2] = [1600.0, 960.0];
pub const MIN_SIZE: [f32; 2] = [1100.0, 680.0];

/// Open the window. With `api`, also serve the control API (see `api.rs`).
///
/// egui is drawn on the CPU by our own renderer (`soft.rs`, `raster.rs`);
/// no GPU is used.
///
/// `open`: a folder to open in a new tab once the last session's tabs are
/// back (`btu open <folder>`).
pub fn run(store: Store, api: bool, open: Option<String>) -> Result<(), String> {
    let settings = crate::settings::Settings::load(&store);
    let place = settings.window;
    if settings.win_e {
        // The program may have moved since Win+E was pointed at it.
        match crate::winkey::refresh() {
            Ok(true) => crate::applog::log("Win+E pointed at this copy of the program again"),
            Ok(false) => {}
            Err(e) => crate::applog::log(&format!("Win+E: {e}")),
        }
    }
    let keep = store.clone();
    soft::run(
        false,
        Box::new(move |ctx| {
            let mut app = App::new(store, ctx, api, false);
            app.perf.renderer = "software".into();
            let c = ctx.clone();
            // Come to the front from the listener itself: while minimized no
            // frames are drawn, so the UI would never get to it.
            app.opens = crate::handoff::serve(&app.store.dir(), move || {
                bring_to_front();
                c.request_repaint();
            });
            if let Some(f) = open {
                app.open_request(Some(f));
            }
            app
        }),
        place,
        Box::new(move |p| {
            let mut s = crate::settings::Settings::load(&keep);
            if s.window != Some(p) {
                s.window = Some(p);
                let _ = s.save(&keep);
            }
        }),
    )
}

/// Another window (`btu window`, from Open in new window or Ctrl+N): it
/// opens on `place` (a folder, or `page:<name>`) alone and at `at`, and
/// leaves the saved tabs and window place to the main window.
pub fn run_extra(store: Store, place: Option<String>, at: Option<crate::settings::WindowPlace>) -> Result<(), String> {
    let at = at.or(crate::settings::Settings::load(&store).window);
    soft::run(
        false,
        Box::new(move |ctx| {
            let mut app = App::new_window(store, ctx, false, false, true);
            app.perf.renderer = "software".into();
            let c = ctx.clone();
            // Takes over `btu open` requests if no other window has them.
            app.opens = crate::handoff::serve(&app.store.dir(), move || {
                bring_to_front();
                c.request_repaint();
            });
            chrome::open_only(&mut app, place.as_deref());
            app
        }),
        at,
        Box::new(|_| {}),
    )
}

/// Start another window on `place` (a folder, or `page:<name>`), a little
/// down and right of this one.
pub fn open_window(store: &Store, place: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let exe = std::env::current_exe().map_err(|e| format!("could not find this program's file: {e}"))?;
    let mut args = vec![
        "--no-elevate".to_string(),
        "--config".into(),
        store.config_path.to_string_lossy().into_owned(),
        "window".into(),
    ];
    if let Some(p) = this_window_place() {
        args.push("--at".into());
        args.push(format!("{},{},{},{},{}", p.x, p.y, p.width, p.height, u8::from(p.maximized)));
    }
    if !place.is_empty() {
        args.push(place.to_string());
    }
    std::process::Command::new(exe)
        .args(&args)
        .creation_flags(DETACHED_PROCESS)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open a new window: {e}"))
}

/// This window's normal place, moved down and right by about a title bar,
/// for a new window to open at.
fn this_window_place() -> Option<crate::settings::WindowPlace> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, GetWindowPlacement, SM_CYCAPTION, SW_SHOWMAXIMIZED, WINDOWPLACEMENT,
    };
    let hwnd = btu_shell::main_window();
    if hwnd == 0 {
        return None;
    }
    let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: `hwnd` is our window; `wp` is a valid WINDOWPLACEMENT with its length set.
    if unsafe { GetWindowPlacement(hwnd as _, &mut wp) } == 0 {
        return None;
    }
    // SAFETY: plain call.
    let step = unsafe { GetSystemMetrics(SM_CYCAPTION) }.max(23) + 9;
    let r = wp.rcNormalPosition;
    Some(crate::settings::WindowPlace {
        x: r.left + step,
        y: r.top + step,
        width: (r.right - r.left).max(0) as u32,
        height: (r.bottom - r.top).max(0) as u32,
        maximized: wp.showCmd == SW_SHOWMAXIMIZED as u32,
    })
}

/// `--at x,y,width,height,maximized` as given to `btu window`.
pub fn parse_place(s: &str) -> Option<crate::settings::WindowPlace> {
    let v: Vec<&str> = s.split(',').map(str::trim).collect();
    let [x, y, w, h, m] = v.as_slice() else { return None };
    Some(crate::settings::WindowPlace {
        x: x.parse().ok()?,
        y: y.parse().ok()?,
        width: w.parse().ok()?,
        height: h.parse().ok()?,
        maximized: *m == "1",
    })
}

/// The recovery window (`btu recovery`, what the recovery ISO starts):
/// full screen, Restore and Drives only.
pub fn run_recovery(store: Store, api: bool) -> Result<(), String> {
    recovery::largest_screen_mode();
    soft::run(
        true,
        Box::new(move |ctx| {
            let mut app = App::new(store, ctx, api, true);
            app.perf.renderer = "software".into();
            app
        }),
        None,
        Box::new(|_| {}),
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    /// Pinned folders, drives and backup health.
    Home,
    /// A folder (the tab's explorer view).
    Files,
    Dashboard,
    Commander,
    Jobs,
    Skip,
    Schedule,
    Restore,
    Destinations,
    Map,
    Clean,
    Log,
    Settings,
    /// Recovery window only: drives, network shares, drivers.
    Drives,
    /// Recovery window only: disks, partition tables, format.
    Disks,
}

/// Result of a background operation, handed back to the UI thread.
pub enum Done {
    Message(Result<String, String>),
    Snapshots(PathBuf, Result<Vec<(String, Snapshot)>, String>),
    Map(Box<Node>),
    Log(Result<String, String>),
    CleanPreview(Box<btu_clean::Preview>),
    CleanReport(btu_clean::Report),
    /// A disk change (or a fresh look): its outcome and every disk now.
    Disks(Option<Result<String, String>>, Vec<btu_jobs::diskmgmt::DiskView>),
    Types(TypesFor, Vec<TypeStat>),
    /// Jobs run: the full result (for the API) and the toast's link to
    /// their entries in the Log page.
    Jobs(Result<String, String>, LogLink),
}

/// A toast about job runs: a short headline, and the runs it reports
/// (job name, start time) for its View log link.
pub struct LogLink {
    headline: String,
    runs: Vec<(String, u64)>,
}

/// Where a file-type count goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TypesFor {
    Job,
    Shared,
}

/// One background operation at a time, so the window never freezes.
pub struct Task {
    pub title: String,
    pub status: Arc<Mutex<String>>,
    done: Arc<Mutex<Option<Done>>>,
    pub cancel: Arc<AtomicBool>,
    pub scan: Option<Arc<ScanProgress>>,
    started: Instant,
    /// Runs jobs: each job shows in the Running window with its own Stop.
    jobs: bool,
}

type Agent = (Arc<AtomicBool>, Arc<Mutex<Vec<String>>>);

pub struct App {
    store: Store,
    tab: Tab,
    cfg: Config,
    state: State,
    cfg_error: Option<String>,
    loaded: Instant,
    task: Option<Task>,
    toast: Option<(String, bool, Instant)>,
    /// The toast's View log link, when it reports job runs.
    toast_link: Option<LogLink>,
    /// The right-most folder status bar drawn this frame; messages show
    /// at its right end.
    status_rect: Option<egui::Rect>,
    editor: Option<editor::Editor>,
    picker: Option<picker::Picker>,
    restore: restore::View,
    backups: backups::View,
    map: map::View,
    clean: clean::View,
    log_repo: String,
    log_text: String,
    /// The Log tab has been shown (its first job's log read).
    log_opened: bool,
    /// The Log page shows the repository's own log instead of job runs.
    log_repo_view: bool,
    /// Every job's runs, newest first, and when they were read.
    log_runs: Option<(Vec<(String, RunRecord)>, Instant)>,
    /// Runs to highlight in the Log page, and whether to scroll to them.
    log_focus: Vec<(String, u64)>,
    log_scroll: bool,
    drives: Vec<drives::Drive>,
    /// Background agent run by this window: stop flag and recent lines.
    agent: Option<Agent>,
    /// Control API, when started with `--api`.
    api: Option<api::Server>,
    perf: Perf,
    /// Files and folders dropped on the window this frame (from Explorer,
    /// or the API's `drop_files`).
    drops: Vec<String>,
    /// The shared skip list tab.
    shared: skiplist::View,
    /// The Settings tab.
    prefs: prefs::View,
    /// The Explorer-style view of every job together.
    commander: commander::View,
    /// Pointer events from the control API, one batch per frame.
    injected: std::collections::VecDeque<Vec<egui::Event>>,
    /// The recovery window (WinPE): Restore and Drives only.
    recovery: bool,
    rec: recovery::View,
    disks: disks::View,
    /// Restart (true) or shut down (false) waiting to be confirmed.
    rec_confirm: Option<bool>,
    /// Jobs asked to run while not administrator, waiting for the user to
    /// restart elevated or run them anyway (without shadow copies).
    unelevated_run: Option<Vec<Job>>,
    /// Open tabs; `tab` is always `tabs[cur]`'s page.
    tabs: Vec<chrome::BTab>,
    cur: usize,
    icons: icons::Icons,
    thumbs: thumbs::Thumbs,
    /// The app-wide settings the explorer uses (pins, sort, hidden files).
    settings: crate::settings::Settings,
    /// Folders and files opened, and changes made, for the Home page.
    history: crate::history::History,
    /// The Home page's history list.
    home: history_view::View,
    ops_tx: std::sync::mpsc::Sender<explorer::OpDone>,
    ops_rx: std::sync::mpsc::Receiver<explorer::OpDone>,
    /// Lower-case paths last cut to the clipboard (shown dimmed).
    cut: std::collections::HashSet<String>,
    /// Ctrl+V was pressed this frame (egui sends nothing when only files
    /// are on the clipboard).
    paste_key: bool,
    /// The address bar while a path is being typed.
    address_edit: Option<String>,
    search_focus: bool,
    /// A pinned tab being renamed: which, and the name typed so far.
    tab_rename: Option<(usize, String)>,
    /// The name typed for a new tab snapshot.
    snap_name: String,
    /// Sidebar sections folded away.
    collapsed: std::collections::HashSet<String>,
    /// The sidebar's width as last drawn.
    sidebar_w: f32,
    /// Bumped when the layout is reset, so the sidebar forgets its width.
    layout_gen: u32,
    /// The folder last shown in a folder view (for the Settings page).
    last_folder: String,
    /// The sidebar's folder tree.
    tree: tree::Tree,
    /// The pane being drawn is the one the keyboard works in.
    pane_focus: bool,
    /// The window was in front last frame.
    was_focused: bool,
    /// Files dragged out of the window, for the shell's drag loop to take
    /// once this frame is shown.
    drag_out: Option<Vec<String>>,
    /// Windows' right-click menu, to show once this frame is drawn.
    shell_menu: Option<explorer::ShellMenu>,
    /// The folder the sidebar tree was last opened down to, and under which
    /// root.
    tree_at: String,
    /// The sidebar root a new tab or pane opened from the tree is browsed
    /// under (taken when it is made).
    tree_pick: Option<String>,
    /// The folder last clicked in the sidebar tree, which Del and Shift+Del
    /// then delete while it is the folder shown. Cleared by a click outside
    /// the sidebar; `None` for a pinned folder or drive itself.
    tree_del: Option<String>,
    /// A sidebar tree folder being renamed, or about to be (a slow second
    /// click on it).
    tree_rename: Option<chrome::TreeRename>,
    /// When the open tabs were last saved (at most once a second).
    session_saved: Instant,
    /// `btu open` requests from other copies of the program (None: Home).
    opens: Option<std::sync::mpsc::Receiver<Option<String>>>,
    /// Another window (`btu window`): it neither reopens nor saves the
    /// main window's tabs.
    extra: bool,
}

/// How expensive drawing is, for the control API.
#[derive(Default)]
struct Perf {
    /// How the window is drawn.
    renderer: String,
    /// Our own UI code in the last frame.
    ui_ms: f32,
    /// The previous frame's whole cost, drawing and showing included.
    frame_ms: f32,
    frames: u64,
    /// `bench_frames`: frames still to draw back to back.
    bench_left: u32,
    bench_last: Option<Instant>,
    /// Wall-clock time from one frame to the next, painting included:
    /// what each step of dragging a window inside ours costs.
    bench_ms: Vec<f32>,
}

impl Perf {
    /// Median, 90th percentile and worst of the last `bench_frames` run.
    pub fn bench_summary(&self) -> Option<[f32; 3]> {
        if self.bench_left > 0 || self.bench_ms.is_empty() {
            return None;
        }
        let mut v = self.bench_ms.clone();
        v.sort_by(f32::total_cmp);
        let at = |q: f32| v[((v.len() - 1) as f32 * q) as usize];
        Some([at(0.5), at(0.9), v[v.len() - 1]])
    }
}

impl App {
    fn new(store: Store, ctx: &egui::Context, api: bool, recovery: bool) -> App {
        App::new_window(store, ctx, api, recovery, false)
    }

    fn new_window(store: Store, ctx: &egui::Context, api: bool, recovery: bool, extra: bool) -> App {
        ctx.set_pixels_per_point(ctx.pixels_per_point().max(1.0));
        style::install(ctx);
        if recovery {
            picker::use_built_in();
        }
        let store_for_settings = store.clone();
        let (ops_tx, ops_rx) = std::sync::mpsc::channel();
        let mut app = App {
            store,
            tab: if recovery { Tab::Restore } else { Tab::Home },
            cfg: Config::default(),
            state: State::default(),
            cfg_error: None,
            loaded: Instant::now(),
            task: None,
            toast: None,
            toast_link: None,
            status_rect: None,
            editor: None,
            picker: None,
            restore: restore::View::default(),
            backups: backups::View::default(),
            map: map::View::default(),
            clean: clean::View::default(),
            log_repo: String::new(),
            log_text: String::new(),
            log_opened: false,
            log_repo_view: false,
            log_runs: None,
            log_focus: Vec::new(),
            log_scroll: false,
            drives: drives::list(),
            agent: None,
            api: None,
            perf: Perf::default(),
            drops: Vec::new(),
            shared: skiplist::View::default(),
            prefs: prefs::View::default(),
            commander: commander::View::default(),
            injected: Default::default(),
            recovery,
            rec: recovery::View::default(),
            disks: disks::View::default(),
            rec_confirm: None,
            unelevated_run: None,
            tabs: vec![chrome::BTab::new(chrome::Place::Page(Tab::Home))],
            cur: 0,
            icons: icons::Icons::new(ctx),
            thumbs: thumbs::Thumbs::new(ctx),
            settings: crate::settings::Settings::load(&store_for_settings),
            history: crate::history::History::none(),
            home: history_view::View::default(),
            ops_tx,
            ops_rx,
            cut: Default::default(),
            paste_key: false,
            address_edit: None,
            search_focus: false,
            tab_rename: None,
            snap_name: String::new(),
            collapsed: Default::default(),
            sidebar_w: 0.0,
            layout_gen: 0,
            last_folder: String::new(),
            tree: tree::Tree::new(),
            pane_focus: true,
            was_focused: true,
            drag_out: None,
            shell_menu: None,
            tree_at: String::new(),
            tree_pick: None,
            tree_del: None,
            tree_rename: None,
            session_saved: Instant::now(),
            opens: None,
            extra,
        };
        app.reload();
        sizes::init(&app.store.dir(), ctx);
        tags::init(&app.store.dir());
        if !recovery {
            app.icons.remember(app.store.dir().join("icons.cache"));
            // The recovery window keeps the dark colours.
            style::set_light(ctx, app.settings.light);
            app.tidy_jobs();
            let days = app.settings.history.days();
            app.history = crate::history::History::load(&crate::history::path(&app.store), days, now_secs());
            if app.settings.seed_pins(chrome::standard_folders()) {
                app.save_settings();
            }
            if !extra && let Some(s) = app.settings.session.clone() {
                chrome::restore_session(&mut app, &s);
            }
            chrome::restore_layout(&mut app);
            // A job that backs up a whole disk needs the disk ids, and
            // without admin rights those come from a slow PowerShell call:
            // read them now, in the background, not when Jobs is clicked.
            let disk_jobs = app.cfg.jobs.iter().any(|j| {
                j.sources.iter().any(|s| btu_scan::partitions::parse_disk_source(s).is_some())
            });
            if disk_jobs {
                btu_jobs::newpart::prefetch_disk_ids();
            }
        }
        if api {
            match api::start(&app.store.dir(), ctx) {
                Ok(s) => app.api = Some(s),
                Err(e) => app.toast(e, false),
            }
        }
        if let Some(j) = app.cfg.jobs.iter().find(|j| j.kind.uses_repo()) {
            app.restore.repo = j.destination.clone();
            app.log_repo = j.destination.clone();
        }
        app
    }

    /// Jobs saved when ticking a file meant "its folder, less everything
    /// else": a folder mostly left out becomes what is kept of it (see
    /// `Selection::fold`), so what was never picked shows as not backed
    /// up rather than excluded. Jobs that take one folder are left alone.
    fn tidy_jobs(&mut self) {
        let mut cfg = self.cfg.clone();
        let mut names = Vec::new();
        for j in cfg.jobs.iter_mut().filter(|j| !j.kind.one_source() && !j.skip.is_empty()) {
            let before = j.selection();
            let mut sel = before.clone();
            sel.fold(&files::children);
            if sel != before {
                j.sources = sel.sources;
                j.skip = sel.skip;
                names.push(j.name.clone());
            }
        }
        if names.is_empty() || cfg.jobs.iter().any(|j| j.validate().is_err()) {
            return;
        }
        match self.store.save(&cfg) {
            Ok(()) => {
                crate::applog::log(&format!("tidied what {} back up: picked items, not exclusions", names.join(", ")));
                self.cfg = cfg;
            }
            Err(e) => self.toast(e, false),
        }
    }

    fn reload(&mut self) {
        match self.store.load() {
            Ok(c) => {
                self.cfg = c;
                self.cfg_error = None;
            }
            Err(e) => self.cfg_error = Some(e),
        }
        self.state = self.store.load_state();
        self.loaded = Instant::now();
    }

    /// Save the explorer's settings, keeping what other pages saved.
    fn save_settings(&mut self) {
        let mut s = crate::settings::Settings::load(&self.store);
        s.pins = self.settings.pins.clone();
        s.pins_set = self.settings.pins_set;
        s.explorer = self.settings.explorer;
        // Another window leaves the main window's tabs and layout as saved.
        if !self.extra {
            s.session = self.settings.session.clone();
            s.layout = self.settings.layout.clone();
        }
        s.light = self.settings.light;
        s.folders = self.settings.folders.clone();
        s.history = self.settings.history;
        s.drive_colors = self.settings.drive_colors.clone();
        s.tab_drive = self.settings.tab_drive;
        s.snapshots = self.settings.snapshots.clone();
        s.sidebar = self.settings.sidebar.clone();
        if let Err(e) = s.save(&self.store) {
            self.toast(e, false);
        }
        self.settings = s;
    }

    /// Open what `btu open` asked for (None: Home) in a new tab.
    /// The new tab goes where Settings says (`win_e_tab`).
    fn open_request(&mut self, folder: Option<String>) {
        let at = match crate::settings::Settings::load(&self.store).win_e_tab {
            crate::settings::NewTabPlace::NextToCurrent => self.cur + 1,
            crate::settings::NewTabPlace::End => self.tabs.len(),
        };
        let place = match folder {
            Some(f) if btu_shell::disk_path(&f).is_dir() => chrome::Place::Folder(f),
            Some(f) => {
                self.toast(format!("{f} isn't a folder"), false);
                chrome::Place::Page(Tab::Home)
            }
            None => chrome::Place::Page(Tab::Home),
        };
        chrome::new_at(self, place, at, false);
    }

    /// Requests from `btu open` (Win+E): a tab each, and the window comes
    /// to the front.
    fn take_opens(&mut self) {
        let got: Vec<Option<String>> = match &self.opens {
            Some(rx) => rx.try_iter().collect(),
            None => return,
        };
        if got.is_empty() {
            return;
        }
        for f in got {
            self.open_request(f);
        }
        bring_to_front();
    }

    /// Put `e` in the history (stamped now), if its kind is recorded.
    fn record(&mut self, mut e: crate::history::Entry) {
        if self.recovery || !self.settings.history.records(e.kind) {
            return;
        }
        e.t = now_secs();
        if let Err(err) = self.history.add(e) {
            self.toast(format!("history: {err}"), false);
        }
    }

    fn toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.toast = Some((msg.into(), ok, Instant::now()));
        self.toast_link = None;
    }

    /// Open the Log page at `runs`' entries, highlighted.
    fn view_runs(&mut self, runs: Vec<(String, u64)>) {
        self.log_repo_view = false;
        self.log_runs = None;
        self.log_focus = runs;
        self.log_scroll = true;
        chrome::open_page(self, Tab::Log);
    }

    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    /// Run `work` on a background thread. It gets a status setter and a
    /// cancel flag, and returns what the UI should do with the result.
    pub fn spawn(
        &mut self,
        ctx: &egui::Context,
        title: impl Into<String>,
        scan: Option<Arc<ScanProgress>>,
        work: impl FnOnce(&dyn Fn(String), &AtomicBool) -> Done + Send + 'static,
    ) {
        if self.task.is_some() {
            self.toast(
                "Something is already running; wait for it to finish.",
                false,
            );
            return;
        }
        let status = Arc::new(Mutex::new(String::new()));
        let done = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let (s2, d2, c2, ctx2) = (status.clone(), done.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let last = Mutex::new(Instant::now() - Duration::from_secs(1));
            let set = |m: String| {
                let mut l = last.lock().expect("status lock");
                if l.elapsed() >= Duration::from_millis(100) {
                    *l = Instant::now();
                    *s2.lock().expect("status lock") = m;
                    ctx2.request_repaint();
                }
            };
            let r = work(&set, &c2);
            *d2.lock().expect("done lock") = Some(r);
            ctx2.request_repaint();
        });
        self.task = Some(Task {
            title: title.into(),
            status,
            done,
            cancel,
            scan,
            started: Instant::now(),
            jobs: false,
        });
    }

    fn poll_task(&mut self) {
        let finished = self
            .task
            .as_ref()
            .and_then(|t| t.done.lock().expect("done lock").take());
        let Some(done) = finished else { return };
        self.task = None;
        match done {
            Done::Message(Ok(m)) => self.toast(m, true),
            Done::Message(Err(m)) => self.toast(m, false),
            Done::Jobs(r, link) => {
                match r {
                    Ok(m) => self.toast(m, true),
                    Err(m) => self.toast(m, false),
                }
                self.toast_link = Some(link);
                self.log_runs = None;
            }
            Done::Snapshots(repo, r) => match r {
                Ok(s) => self.restore.set_snapshots(repo, s),
                Err(e) => self.toast(e, false),
            },
            Done::Map(node) => self.map.set(*node),
            Done::Disks(r, list) => {
                self.disks.set(list);
                match r {
                    Some(Ok(m)) => self.toast(m, true),
                    Some(Err(m)) => self.toast(m, false),
                    None => {}
                }
            }
            Done::Log(Ok(t)) => self.log_text = t,
            Done::Log(Err(e)) => self.toast(e, false),
            Done::CleanPreview(p) => clean::got_preview(self, *p),
            Done::CleanReport(r) => {
                self.toast(r.summary(), r.failed.is_empty());
                self.clean.set_report(r);
                self.drives = drives::list();
            }
            Done::Types(TypesFor::Job, found) => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.found = Some(found);
                }
            }
            Done::Types(TypesFor::Shared, found) => self.shared.found = Some(found),
        }
        if self.recovery {
            // Shares, drivers and restores add drives.
            self.drives = drives::list();
        }
        if let Some(w) = self.restore.archive.as_mut().and_then(|a| a.whole.as_mut()) {
            w.reread();
        }
        self.backups.dirty = true;
        self.reload();
    }

    fn run_jobs(&mut self, ctx: &egui::Context, jobs: Vec<Job>) {
        if jobs.is_empty() {
            return;
        }
        // Without administrator rights there is no shadow copy: say so
        // before starting, not in the summary at the end.
        if !self.recovery
            && jobs.iter().any(|j| j.vss != btu_jobs::config::Vss::Off)
            && !crate::elevate::is_elevated()
        {
            self.unelevated_run = Some(jobs);
            return;
        }
        self.start_jobs(ctx, jobs);
    }

    /// Asks what to do with jobs started while not administrator.
    fn unelevated_window(&mut self, ctx: &egui::Context) {
        let Some(jobs) = self.unelevated_run.clone() else { return };
        let what = if jobs.len() == 1 { format!("'{}'", jobs[0].name) } else { format!("{} jobs", jobs.len()) };
        let mut close = false;
        egui::Window::new("Not running as administrator")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "BTU isn't running as administrator, so {what} can't use a shadow copy.\n\
                     Files that are open or locked (a running WSL or virtual machine disk, for one) \
                     are read live: they may be skipped or saved half-changed."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if style::primary(ui, true, icon::SHIELD, "Restart as administrator").clicked() {
                        close = true;
                        prefs::restart_as_admin(self, ctx);
                    }
                    if ui.button("Run anyway").clicked() {
                        close = true;
                        self.start_jobs(ctx, jobs.clone());
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.unelevated_run = None;
        }
    }

    fn start_jobs(&mut self, ctx: &egui::Context, jobs: Vec<Job>) {
        let store = self.store.clone();
        let title = if jobs.len() == 1 {
            format!("Running '{}'", jobs[0].name)
        } else {
            format!("Running {} jobs", jobs.len())
        };
        use_child_jobs();
        self.spawn(ctx, title, None, move |set, cancel| {
            let mut lines = Vec::new();
            let mut all_ok = true;
            let (mut failed, mut incomplete, mut runs) = (0, 0, Vec::new());
            for j in &jobs {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let rec =
                    runner::run_job_isolated(&store, j, &mut |m| set(format!("{}: {m}", j.name)));
                // Missing files are worth a red toast even though the run
                // itself counts as ok.
                all_ok &= rec.ok && rec.unreadable == 0;
                if !rec.ok {
                    failed += 1;
                } else if rec.unreadable > 0 {
                    incomplete += 1;
                }
                runs.push((j.name.clone(), rec.started));
                lines.push(format!(
                    "{} '{}': {}",
                    if !rec.ok {
                        "FAILED"
                    } else if rec.unreadable > 0 {
                        "INCOMPLETE"
                    } else {
                        "OK"
                    },
                    j.name,
                    rec.summary
                ));
            }
            let text = lines.join("\n");
            let headline = jobs_headline(&jobs, runs.len(), failed, incomplete);
            Done::Jobs(if all_ok { Ok(text) } else { Err(text) }, LogLink { headline, runs })
        });
        if let Some(t) = self.task.as_mut() {
            t.jobs = true;
        }
    }
}

/// The toast's one line about a run of `jobs`, `ran` of which ran.
fn jobs_headline(jobs: &[Job], ran: usize, failed: usize, incomplete: usize) -> String {
    if ran == 1 {
        let name = &jobs[0].name;
        return if failed > 0 {
            format!("'{name}' failed")
        } else if incomplete > 0 {
            format!("'{name}' finished, but some files couldn't be read")
        } else {
            format!("'{name}' finished")
        };
    }
    let mut bad = Vec::new();
    if failed > 0 {
        bad.push(format!("{failed} failed"));
    }
    if incomplete > 0 {
        bad.push(format!("{incomplete} missed files"));
    }
    match (ran, bad.is_empty()) {
        (0, _) => "Stopped before any job ran".into(),
        (_, true) => format!("{ran} jobs finished"),
        _ => format!("{ran} jobs ran: {}", bad.join(", ")),
    }
}

/// A red "Stop job" button, always the same size.
fn stop_button(ui: &mut egui::Ui) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new("■ Stop job").strong().color(Color32::WHITE))
            .fill(RED())
            .min_size(egui::vec2(104.0, 28.0)),
    )
}

impl App {
    /// Floating window listing every running job, each with its own Stop,
    /// plus any other background task with its Cancel.
    fn running_window(&mut self, ctx: &egui::Context) {
        let jobs = runner::running();
        let other = self.task.as_ref().filter(|t| !t.jobs);
        if jobs.is_empty() && other.is_none() {
            return;
        }
        egui::Window::new("Running")
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
            .resizable(false)
            .collapsible(false)
            .movable(false)
            .default_width(620.0)
            .show(ctx, |ui| {
                ui.set_width(620.0);
                egui::Grid::new("running_jobs")
                    .num_columns(4)
                    .spacing(egui::vec2(12.0, 8.0))
                    .show(ui, |ui| {
                        for (name, status, el) in &jobs {
                            if stop_button(ui).clicked() {
                                runner::stop_job(name);
                            }
                            ui.label(RichText::new(name).family(style::semibold()));
                            ui.label(RichText::new(fmt_elapsed(*el)).color(MUTED()));
                            ui.add_sized(
                                egui::vec2(360.0, 18.0),
                                egui::Label::new(RichText::new(status).size(11.5).color(MUTED())).truncate(),
                            );
                            ui.end_row();
                        }
                        if let Some(t) = other {
                            let cancel = ui.add(
                                egui::Button::new("Cancel").min_size(egui::vec2(104.0, 28.0)),
                            );
                            if cancel.clicked() {
                                t.cancel.store(true, Ordering::Relaxed);
                                if let Some(sp) = &t.scan {
                                    sp.cancel.store(true, Ordering::Relaxed);
                                }
                            }
                            ui.label(RichText::new(&t.title).family(style::semibold()));
                            ui.label(RichText::new(fmt_elapsed(t.started.elapsed())).color(MUTED()));
                            let st = t.status.lock().expect("status lock").clone();
                            ui.add_sized(
                                egui::vec2(360.0, 18.0),
                                egui::Label::new(RichText::new(st).size(11.5).color(MUTED())).truncate(),
                            );
                            ui.end_row();
                        }
                    });
            });
    }

    /// The last result for a minute: at the right end of the folder
    /// status bar, or bottom right of the window on pages without one.
    fn toast_area(&mut self, ctx: &egui::Context) {
        let Some((msg, ok, at)) = &self.toast else { return };
        if at.elapsed() > Duration::from_secs(60) {
            self.toast = None;
            return;
        }
        let color = if *ok { GREEN() } else { RED() };
        let (msg, mut close, mut view) = (msg.clone(), false, false);
        let headline = self.toast_link.as_ref().map(|l| l.headline.clone());
        let area = egui::Area::new(egui::Id::unique("toast"));
        // Room for the text: most of the status bar, or a fixed width.
        let text_w = self.status_rect.map_or(480.0, |r| (r.width() * 0.6).clamp(160.0, 560.0));
        let (area, in_bar) = match self.status_rect {
            Some(r) => (area.fixed_pos(r.right_center() - egui::vec2(6.0, 0.0)).pivot(egui::Align2::RIGHT_CENTER), true),
            None => (area.anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -14.0)), false),
        };
        area.show(ctx, |ui| {
            let frame = if in_bar {
                // Cover the bar's own text if the pane is narrow.
                egui::Frame::new().fill(style::BG()).inner_margin(Margin::symmetric(8, 0))
            } else {
                egui::Frame::new()
                    .fill(SURFACE())
                    .stroke(Stroke::new(1.0, color))
                    .corner_radius(8)
                    .inner_margin(Margin::same(8))
            };
            frame.show(ui, |ui| {
                ui.horizontal(|ui| {
                    // One short line: a job run's headline, or the message's
                    // first line cut to fit, the whole of it on hover.
                    let (text, linked) = match &headline {
                        Some(h) => (h.clone(), true),
                        None => (msg.lines().next().unwrap_or_default().to_string(), false),
                    };
                    let mark = if *ok { icon::DONE } else { icon::ERROR };
                    ui.label(RichText::new(mark).size(12.0).color(color));
                    let r = ui
                        .scope(|ui| {
                            ui.set_max_width(text_w);
                            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).truncate())
                        })
                        .inner;
                    if !linked {
                        r.on_hover_text(msg.clone());
                    }
                    if linked && ui.link(RichText::new("View log").size(12.0)).clicked() {
                        view = true;
                    }
                    if ui.small_button(icon::CLOSE).clicked() {
                        close = true;
                    }
                });
            });
        });
        if view && let Some(l) = self.toast_link.take() {
            self.view_runs(l.runs);
            close = true;
        }
        if close {
            self.toast = None;
            self.toast_link = None;
        }
    }
}

fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Run jobs in their own processes from now on, so one can be stopped.
fn use_child_jobs() {
    if let Ok(exe) = std::env::current_exe() {
        runner::use_child_process(exe);
    }
}

/// Green/amber/red, as text and colour, for one job.
fn job_health(job: &Job, state: &State, now: u64) -> (Color32, String) {
    let last = state.last.get(&job.name);
    let ok = state.last_ok.get(&job.name);
    if !job.enabled {
        return (Color32::GRAY, "Off".into());
    }
    if let Some(r) = last
        && !r.ok
    {
        return (RED(), format!("Last run failed {}", time::ago(r.finished, now)));
    }
    let Some(ok) = ok else {
        return (AMBER(), "Never run".into());
    };
    if state.missing.contains(&job.name) {
        return (RED(), "No backups found at the destination".into());
    }
    // Overdue once more runs were due since the last good one than a busy
    // or sleeping PC explains.
    let allowed = match job.schedule {
        Schedule::Manual => usize::MAX,
        Schedule::Every { .. } => 3,
        _ => 2,
    };
    let missed = if allowed == usize::MAX {
        0
    } else {
        job.schedule.runs_between(ok.finished + 1, now).len()
    };
    let text = format!("Last good run {}", time::ago(ok.finished, now));
    if missed >= allowed {
        return (AMBER(), format!("Overdue: {text}"));
    }
    match last {
        Some(r) if r.unreadable > 0 => (
            AMBER(),
            format!(
                "{text}, but {} {} could not be backed up",
                r.unreadable,
                if r.unreadable == 1 { "file" } else { "files" }
            ),
        ),
        _ => (GREEN(), text),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl App {
    /// Events the control API wants in the next frame (`pointer_click`).
    pub fn take_injected(&mut self) -> Option<Vec<egui::Event>> {
        self.injected.pop_front()
    }

    /// Run a drag out of the window (see `explorer::leaving_window`). It
    /// blocks until the button is let go, which egui never sees, so a
    /// release is sent to it afterwards.
    pub fn run_drag_out(&mut self, ctx: &egui::Context) {
        let Some(paths) = self.drag_out.take() else { return };
        if let Err(e) = btu_shell::drag::drag_out(&paths) {
            self.toast(e, false);
        }
        let pos = ctx.input(|i| i.pointer.latest_pos()).unwrap_or_default();
        self.injected.push_back(vec![
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::default() },
            egui::Event::PointerGone,
        ]);
        ctx.request_repaint();
    }

    /// Show Windows' right-click menu ("More options"). It runs its own
    /// message loop until something is picked or it is dismissed, which
    /// egui never sees, so it is told the pointer left afterwards.
    pub fn run_shell_menu(&mut self, ctx: &egui::Context) {
        let Some(m) = self.shell_menu.take() else { return };
        let r = match &m {
            explorer::ShellMenu::Items(paths) => btu_shell::menu::show_for_items(paths),
            explorer::ShellMenu::Background(dir) => btu_shell::menu::show_for_background(dir),
        };
        if let Err(e) = r {
            self.toast(e, false);
        }
        self.injected.push_back(vec![egui::Event::PointerGone]);
        ctx.request_repaint();
    }

    /// The window is closing.
    fn on_exit(&mut self) {
        if !self.recovery {
            self.save_session(true);
            // One icon cache, written by the main window.
            if !self.extra {
                self.icons.save();
            }
        }
        if let Some((stop, _)) = &self.agent {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

impl App {
    /// One frame. `frame_ms` is what the previous frame cost, for the
    /// control API.
    fn frame(&mut self, ui: &mut egui::Ui, frame_ms: f32) {
        let t0 = Instant::now();
        self.perf.frame_ms = frame_ms;
        self.perf.frames += 1;
        if self.perf.bench_left > 0 {
            let now = Instant::now();
            if let Some(last) = self.perf.bench_last {
                self.perf
                    .bench_ms
                    .push((now - last).as_secs_f32() * 1000.0);
            }
            self.perf.bench_last = Some(now);
            self.perf.bench_left -= 1;
            ui.ctx().request_repaint();
        }
        self.draw(ui);
        self.perf.ui_ms = t0.elapsed().as_secs_f32() * 1000.0;
    }

    /// `bench_frames` is running: frames should follow each other at once.
    fn benching(&self) -> bool {
        self.perf.bench_left > 0
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.status_rect = None;
        // Back in front: the sidebar reads its folders again as it shows
        // them (the open folders follow their own changes).
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        if focused && !self.was_focused && self.settings.explorer.live_list != crate::settings::Live::Off {
            self.tree.refresh_all();
        }
        self.was_focused = focused;
        self.poll_task();
        api::poll(self, &ctx);
        self.take_opens();
        if crate::elevate::drives_mapped() {
            self.drives = drives::list();
            self.commander.refresh();
            if let Some(ed) = self.editor.as_mut() {
                ed.refresh_drives();
            }
        }
        if self.task.is_none() && self.loaded.elapsed() > Duration::from_secs(10) {
            self.reload();
        }
        // Look at each destination once, and again after each run, so a
        // job whose backups have gone from it shows it.
        self.backups.look_after_runs(&ctx,&self.cfg.jobs, &self.state);
        self.state.missing = self.backups.missing(&self.state);
        // Keep "x minutes ago" and the agent fresh.
        ctx.request_repaint_after(if !runner::running().is_empty() {
            Duration::from_millis(250)
        } else if self.task.is_some() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(5)
        });

        let dropped: Vec<String> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_string_lossy().into_owned())
                .filter(|p| !p.is_empty())
                .collect()
        });
        self.drops.extend(dropped);

        menu::set_shared(&ctx, &self.cfg.skip.paths);
        if self.recovery {
            recovery::nav(self, ui);
        } else {
            self.icons.frame(&ctx);
            self.thumbs.frame(&ctx);
            self.tree.poll(&ctx);
            self.commander.tree.poll(&ctx);
            explorer::poll_ops(self);
            chrome::keys(self, &ctx);
            chrome::tab_strip(self, ui);
            chrome::toolbar(self, ui);
            chrome::sidebar(self, ui, &ctx);
        }

        let split = !self.recovery && self.tabs[self.cur].panes.len() > 1;
        let frame = if split {
            egui::Frame::new().fill(style::BG())
        } else {
            self.page_frame(&ctx)
        };
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            if split {
                chrome::split_view(self, ui, &ctx);
            } else {
                self.page(ui, &ctx);
            }
        });
        explorer::drag_ghost(&ctx);
        if let Some(paths) = explorer::leaving_window(&ctx) {
            self.drag_out = Some(paths);
        }
        self.running_window(&ctx);
        self.unelevated_window(&ctx);
        self.toast_area(&ctx);
        // Drops only count on the tab they were made on.
        self.drops.clear();
        if let Some(r) = menu::take(&ctx) {
            match menu::apply(self, &ctx, r) {
                Ok(m) => self.toast(m, true),
                Err(e) => self.toast(e, false),
            }
        }
        if !self.recovery {
            chrome::track(self);
            self.save_session(false);
        }
    }

    /// Save the open tabs and panes when they changed, at most once a
    /// second unless `now` (the window is closing).
    fn save_session(&mut self, now: bool) {
        if self.extra || !now && self.session_saved.elapsed() < Duration::from_secs(1) {
            return;
        }
        let s = chrome::session(self);
        let l = chrome::layout(self);
        if self.settings.session.as_ref() != Some(&s) || self.settings.layout != l {
            self.settings.session = Some(s);
            self.settings.layout = l;
            self.save_settings();
            self.session_saved = Instant::now();
        }
    }

    /// The margins and fill around the current page.
    fn page_frame(&self, ctx: &egui::Context) -> egui::Frame {
        match self.tab {
            Tab::Files => egui::Frame::new().fill(style::BG()),
            Tab::Home => egui::Frame::new().fill(style::BG()).inner_margin(Margin::symmetric(24, 12)),
            _ => egui::Frame::central_panel(&ctx.global_style()).fill(style::BG()),
        }
    }

    /// The current page's contents.
    fn page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let ctx = ctx.clone();
        match self.tab {
            Tab::Home => chrome::home(self, ui, &ctx),
            Tab::Files => explorer::show(self, ui, &ctx),
            Tab::Dashboard => self.dashboard(ui, &ctx),
            Tab::Commander => commander::show(self, ui, &ctx),
            Tab::Jobs => editor::show(self, ui, &ctx),
            Tab::Skip => skiplist::show(self, ui, &ctx),
            Tab::Schedule => calendar::show(self, ui, &ctx),
            Tab::Restore => restore::show(self, ui, &ctx),
            Tab::Destinations => backups::show(self, ui, &ctx),
            Tab::Map => map::show(self, ui, &ctx),
            Tab::Clean => clean::show(self, ui, &ctx),
            Tab::Log => self.log_tab(ui, &ctx),
            Tab::Settings => prefs::show(self, ui, &ctx),
            Tab::Drives => recovery::show(self, ui, &ctx),
            Tab::Disks => disks::show(self, ui, &ctx),
        }
    }

    fn dashboard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let now = now_secs();
        if let Some(e) = &self.cfg_error {
            ui.colored_label(RED(), style::label(icon::ERROR, &format!("Can't read jobs: {e}")));
        }

        // Overall health banner.
        let healths: Vec<_> = self
            .cfg
            .jobs
            .iter()
            .filter(|j| j.enabled)
            .map(|j| job_health(j, &self.state, now))
            .collect();
        let red = healths.iter().filter(|h| h.0 == RED()).count();
        let amber = healths.iter().filter(|h| h.0 == AMBER()).count();
        let newest = self.state.last_ok.values().map(|r| r.finished).max();
        let (color, ic, headline) = if self.cfg.jobs.is_empty() {
            (Color32::GRAY, icon::INFO, "No backups set up yet".to_string())
        } else if red > 0 {
            (RED(), icon::ERROR, format!("{red} {} failed", if red == 1 { "job" } else { "jobs" }))
        } else if amber > 0 {
            (
                AMBER(),
                icon::WARNING,
                format!("{amber} {} a look", if amber == 1 { "job needs" } else { "jobs need" }),
            )
        } else {
            (GREEN(), icon::DONE, "All backups OK".to_string())
        };
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(color.gamma_multiply(0.16))
            .stroke(Stroke::new(1.0, color.gamma_multiply(0.6)))
            .corner_radius(12)
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(ic).size(26.0).color(color));
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(headline).size(18.0).family(style::semibold()));
                        // With one job its card below already says this.
                        if self.cfg.jobs.len() > 1 {
                            ui.label(RichText::new(match newest {
                                Some(t) => format!(
                                    "Last backup {} ({})",
                                    time::ago(t, now),
                                    time::date(t)
                                ),
                                None => "No backup has finished yet".into(),
                            }).color(MUTED()));
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let enabled: Vec<Job> =
                            self.cfg.jobs.iter().filter(|j| j.enabled).cloned().collect();
                        if style::primary(
                            ui,
                            !self.busy() && !enabled.is_empty(),
                            icon::PLAY,
                            "Run all now",
                        )
                        .clicked()
                        {
                            self.run_jobs(ctx, enabled);
                        }
                        if style::button(ui, icon::ADD, "New job").clicked() {
                            editor::open(self, None);
                        }
                    });
                });
            });
        ui.add_space(10.0);

        // Drives and the scheduler's latest activity beside the jobs.
        egui::Panel::right("dash_side")
            .default_size(420.0)
            .min_size(320.0)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    style::title(ui, icon::DRIVE, "Drives");
                    if style::icon_button(ui, icon::REFRESH, "Refresh").clicked() {
                        self.drives = drives::list();
                    }
                });
                for d in &self.drives {
                    let (Some(total), Some(free)) = (d.total, d.free) else {
                        continue;
                    };
                    if total == 0 {
                        continue;
                    }
                    let used = 1.0 - free as f32 / total as f32;
                    style::card(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::DRIVE).size(16.0).color(ACCENT()));
                            ui.label(RichText::new(&d.root).family(style::semibold()));
                            ui.label(RichText::new(drive_words(d)).color(MUTED()));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("{:.0}%", used * 100.0))
                                        .size(11.5)
                                        .color(if used > 0.9 { RED() } else { MUTED() }),
                                );
                            });
                        });
                        style::bar(
                            ui,
                            ui.available_width(),
                            used,
                            if used > 0.9 { RED() } else { ACCENT() },
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} free of {}",
                                human_bytes(free),
                                human_bytes(total)
                            ))
                            .size(11.5)
                            .color(MUTED()),
                        );
                    });
                    ui.add_space(6.0);
                }
                if let Some((_, lines)) = &self.agent {
                    ui.add_space(10.0);
                    style::title(ui, icon::TIMER, "Scheduler");
                    for l in lines.lock().expect("agent log").iter().rev().take(20) {
                        ui.label(RichText::new(l).size(11.5).color(MUTED()));
                    }
                }
            });

        let mut run = None;
        let mut edit = None;
        let mut toggle = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (i, job) in self.cfg.jobs.iter().enumerate() {
                let (color, text) = job_health(job, &self.state, now);
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        style::dot(ui, color, 6.0);
                        ui.label(RichText::new(&job.name).size(15.0).family(style::semibold()));
                        let (kic, kword) = editor::kind_word(job.kind);
                        style::badge(ui, &style::label(kic, kword), MUTED(), style::SURFACE2());
                        style::badge(
                            ui,
                            &style::label(icon::CALENDAR, &job.schedule.describe()),
                            MUTED(),
                            style::SURFACE2(),
                        );
                        if job.watch {
                            style::badge(ui, &style::label(icon::EYE, "On change"), MUTED(), style::SURFACE2());
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if runner::is_running(&job.name) {
                                if stop_button(ui).clicked() {
                                    runner::stop_job(&job.name);
                                }
                            } else if style::primary(ui, self.task.is_none(), icon::PLAY, "Run now").clicked() {
                                run = Some(i);
                            }
                            if style::button(ui, icon::EDIT, "Edit").clicked() {
                                edit = Some(i);
                            }
                            let mut on = job.enabled;
                            if style::switch(ui, &mut on).changed() {
                                toggle = Some(i);
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(if job.kind == btu_jobs::Kind::Partition {
                            icon::DISC
                        } else {
                            icon::FOLDER
                        }).color(AMBER()));
                        let n = job.skip.len() + job.skip_types.len() + job.exclude.len();
                        if n > 0 {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                style::badge(
                                    ui,
                                    &style::label(icon::BLOCK, &format!("{n} excluded")),
                                    MUTED(),
                                    style::SURFACE2(),
                                );
                                path_line(ui, job);
                            });
                        } else {
                            path_line(ui, job);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&text).color(color));
                        if let Some(t) = btu_jobs::next_run(job, &self.state, now) {
                            ui.label(RichText::new("·").color(MUTED()));
                            ui.label(
                                RichText::new(style::label(
                                    icon::CLOCK,
                                    &schedule::next_words(t, now),
                                ))
                                .color(MUTED()),
                            );
                        }
                    });
                    if let Some(r) = self.state.last.get(&job.name) {
                        // The summary names the unreadable files itself.
                        if !r.summary.is_empty() {
                            ui.add(egui::Label::new(RichText::new(&r.summary).size(11.5).color(MUTED())).truncate());
                        }
                    }
                });
                ui.add_space(8.0);
            }
        });

        if let Some(i) = run {
            let j = self.cfg.jobs[i].clone();
            self.run_jobs(ctx, vec![j]);
        }
        if let Some(i) = edit {
            let name = self.cfg.jobs[i].name.clone();
            editor::open(self, Some(&name));
        }
        if let Some(i) = toggle {
            self.cfg.jobs[i].enabled = !self.cfg.jobs[i].enabled;
            if let Err(e) = self.store.save(&self.cfg) {
                self.toast(e, false);
            }
        }
    }

    /// Start or stop the in-window agent (scheduled and watched jobs).
    pub fn set_agent(&mut self, on: bool) {
        if on && self.agent.is_none() {
            let Some(lock) = service::agent_lock(&self.store) else {
                self.toast(
                    "The schedule is already being run by the BTU service or another window",
                    false,
                );
                return;
            };
            use_child_jobs();
            let stop = Arc::new(AtomicBool::new(false));
            let lines = Arc::new(Mutex::new(Vec::new()));
            let (st, ln, store) = (stop.clone(), lines.clone(), self.store.clone());
            std::thread::spawn(move || {
                let _lock = lock;
                runner::agent(&store, &st, &mut |m| {
                    let mut l = ln.lock().expect("agent log");
                    l.push(format!("{}  {m}", time::date(now_secs())));
                    let n = l.len();
                    if n > 200 {
                        l.drain(..n - 200);
                    }
                })
            });
            self.agent = Some((stop, lines));
        } else if !on && let Some((stop, _)) = self.agent.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn log_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut repo_view = self.log_repo_view;
        style::page_header(ui, icon::LIST, "Log", |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new(style::label(icon::LIBRARY, "Repository log")).selected(repo_view)).clicked() {
                    repo_view = true;
                }
                if ui.add(egui::Button::new(style::label(icon::HISTORY, "Job runs")).selected(!repo_view)).clicked() {
                    repo_view = false;
                }
            });
        });
        self.log_repo_view = repo_view;
        if repo_view {
            self.repo_log(ui, ctx);
        } else {
            self.runs_log(ui);
        }
    }

    /// Every job's runs, newest first, one readable entry each; the ones a
    /// toast's View log link points at highlighted and scrolled to.
    fn runs_log(&mut self, ui: &mut egui::Ui) {
        if self.log_runs.as_ref().is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(5)) {
            let mut all: Vec<(String, RunRecord)> = Vec::new();
            for j in &self.cfg.jobs {
                all.extend(self.store.runs(&j.name).into_iter().map(|r| (j.name.clone(), r)));
            }
            all.sort_by_key(|r| std::cmp::Reverse(r.1.started));
            all.truncate(300);
            self.log_runs = Some((all, Instant::now()));
        }
        let runs = self.log_runs.as_ref().map(|r| &r.0).cloned().unwrap_or_default();
        if runs.is_empty() {
            ui.add_space(10.0);
            ui.label(RichText::new("No job has run yet").color(MUTED()));
            return;
        }
        let mut scroll = std::mem::take(&mut self.log_scroll);
        egui::ScrollArea::vertical().id_salt("runs_log").auto_shrink([false, false]).show(ui, |ui| {
            for (name, r) in &runs {
                let focused = self.log_focus.iter().any(|(n, t)| n == name && *t == r.started);
                let text = if focused { style::ON_TINT() } else { style::TEXT() };
                let resp = egui::Frame::new()
                    .fill(if focused { style::ACCENT_BG() } else { SURFACE() })
                    .stroke(Stroke::new(if focused { 2.0 } else { 1.0 }, if focused { style::ACCENT() } else { style::BORDER() }))
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (mark, word, color) = if !r.ok {
                                (icon::ERROR, "Failed", RED())
                            } else if r.unreadable > 0 {
                                (icon::WARNING, "Missed files", style::AMBER())
                            } else {
                                (icon::DONE, "Finished", GREEN())
                            };
                            ui.label(RichText::new(style::label(mark, word)).strong().color(color));
                            ui.label(RichText::new(name).size(14.0).family(style::semibold()).color(text));
                            let mut when = vec![
                                btu_core::time::date(r.started),
                                rules::took(r.finished.saturating_sub(r.started)),
                            ];
                            if let Some(k) = r.kind {
                                when.push(editor::kind_word(k).1.to_string());
                            }
                            ui.label(RichText::new(when.join("  ·  ")).color(if focused { text } else { MUTED() }));
                        });
                        ui.add_space(4.0);
                        for part in r.summary.split("; ").map(str::trim).filter(|p| !p.is_empty()) {
                            let bad = part.contains("FAILED") || part.contains("failed") || part.contains("couldn't");
                            ui.horizontal_top(|ui| {
                                ui.label(RichText::new("•").color(MUTED()));
                                ui.add(
                                    egui::Label::new(RichText::new(part).size(12.5).color(if bad { RED() } else { text }))
                                        .wrap(),
                                );
                            });
                        }
                    })
                    .response;
                if focused && std::mem::take(&mut scroll) {
                    resp.scroll_to_me(Some(egui::Align::Center));
                }
                ui.add_space(6.0);
            }
        });
    }

    /// The raw log a repository keeps in its `logs` folder.
    fn repo_log(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let repos: Vec<(String, String)> = self
            .cfg
            .jobs
            .iter()
            .filter(|j| j.kind.uses_repo())
            .map(|j| (j.name.clone(), j.destination.clone()))
            .collect();
        // First visit: the first job's log (a few small files, read here).
        if !self.log_opened {
            self.log_opened = true;
            if self.log_text.is_empty()
                && !self.log_repo.trim().is_empty()
                && let Ok(t) = read_log(std::path::Path::new(self.log_repo.trim()))
            {
                self.log_text = t;
            }
        }
        let mut show = false;
        ui.horizontal(|ui| {
            for (name, dest) in &repos {
                let on = self.log_repo.trim().eq_ignore_ascii_case(dest.trim());
                if ui
                    .add(egui::Button::new(style::label(icon::LIBRARY, name)).selected(on))
                    .on_hover_text(dest)
                    .clicked()
                {
                    self.log_repo = dest.clone();
                    show = true;
                }
            }
            if !repos.is_empty() {
                ui.add_space(10.0);
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.log_repo)
                    .desired_width(420.0),
            );
            picker::button(&mut self.picker, ui, PickTarget::LogRepo, &self.log_repo);
            if ui
                .add_enabled(
                    !self.busy() && !self.log_repo.trim().is_empty(),
                    egui::Button::new(style::label(icon::REFRESH, "Show")),
                )
                .clicked()
            {
                show = true;
            }
        });
        if let Some(p) = picker::inline(&mut self.picker, ui, PickTarget::LogRepo) {
            self.log_repo = p;
        }
        if show && !self.busy() {
            let repo = PathBuf::from(self.log_repo.trim());
            self.spawn(ctx, "Reading log", None, move |_, _| Done::Log(read_log(&repo)));
        }
        ui.add_space(6.0);
        if let Some((_, lines)) = &self.agent {
            egui::CollapsingHeader::new(
                RichText::new(style::label(icon::TIMER, "Scheduler activity")).family(style::semibold()),
            )
            .default_open(false)
            .show(ui, |ui| {
                for l in lines.lock().expect("agent log").iter().rev().take(50) {
                    ui.label(RichText::new(l).monospace().color(MUTED()));
                }
            });
            ui.add_space(4.0);
        }
        egui::Frame::new()
            .fill(style::FIELD())
            .stroke(Stroke::new(1.0, style::BORDER()))
            .corner_radius(8)
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if self.log_text.is_empty() {
                    ui.label(RichText::new("No log").color(MUTED()));
                    return;
                }
                egui::ScrollArea::both()
                    .id_salt("log_text")
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.log_text.as_str())
                                .font(egui::TextStyle::Monospace)
                                .frame(egui::Frame::NONE)
                                .desired_width(f32::INFINITY),
                        );
                    });
            });
    }
}

fn read_log(repo: &std::path::Path) -> Result<String, String> {
    let dir = repo.join("logs");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    files.sort();
    let mut text = String::new();
    for f in files.iter().rev().take(3).rev() {
        text.push_str(&std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?);
    }
    Ok(text)
}

/// "Working" indicator: a ring of dots that steps 4 times a second.
///
/// egui's `Spinner` asks for a new frame every frame. With no vsync (our
/// software renderer) that redrew the window ~500 times a second during a
/// backup and doubled the CPU the backup used.
pub fn busy_marker(ui: &mut egui::Ui) {
    const STEP: Duration = Duration::from_millis(250);
    let size = ui.text_style_height(&egui::TextStyle::Body);
    let (r, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let step = (ui.input(|i| i.time) / STEP.as_secs_f64()) as usize % 8;
    let color = ui.visuals().strong_text_color();
    for k in 0..8 {
        let a = k as f32 * std::f32::consts::TAU / 8.0;
        let p = r.center() + egui::vec2(a.cos(), a.sin()) * size * 0.36;
        let lit = (step + 8 - k) % 8;
        ui.painter()
            .circle_filled(p, size * 0.09, color.gamma_multiply(1.0 - lit as f32 / 9.0));
    }
    ui.ctx().request_repaint_after(STEP);
}

/// "Local disk · NTFS", or the drive's own name and its file system.
pub fn drive_words(d: &drives::Drive) -> String {
    use drives::DriveKind as K;
    let name = if !d.label.is_empty() {
        d.label.as_str()
    } else {
        match d.kind {
            K::Fixed => "Local disk",
            K::Removable => "Removable disk",
            K::Network => "Network drive",
            K::Optical => "Optical drive",
            K::RamDisk => "RAM disk",
            K::Unknown => "Drive",
        }
    };
    if d.filesystem.is_empty() {
        name.to_string()
    } else {
        format!("{name} · {}", d.filesystem)
    }
}

/// A filled circle, for status colours.
pub fn dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    style::dot(ui, color, radius);
}

/// One entry in the menu on the left.
/// "sources → destination" on one line, cut short to fit (full on hover).
fn path_line(ui: &mut egui::Ui, job: &Job) {
    let text = format!("{}  {}  {}", job.sources.join(", "), icon::FORWARD, job.destination);
    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.add(egui::Label::new(&text).truncate()).on_hover_text(&text);
    });
}

fn nav_item(ui: &mut egui::Ui, selected: bool, ic: &str, text: &str) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 8, ACCENT_BG());
        p.rect_filled(
            egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 7.0), egui::vec2(3.0, 16.0)),
            2,
            ACCENT(),
        );
    } else if r.hovered() {
        p.rect_filled(rect, 8, SURFACE());
    }
    let fg = if selected { style::ON_TINT() } else { style::TEXT() };
    p.text(
        rect.left_center() + egui::vec2(12.0, 0.0),
        egui::Align2::LEFT_CENTER,
        ic,
        egui::FontId::proportional(14.0),
        if selected { style::ON_TINT() } else { MUTED() },
    );
    p.text(
        rect.left_center() + egui::vec2(36.0, 0.0),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::new(13.0, if selected { style::semibold() } else { egui::FontFamily::Proportional }),
        fg,
    );
    r
}

/// Show the main window (restored if minimized) in front of the others.
/// Safe from any thread.
fn bring_to_front() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow};
    let h = btu_shell::main_window() as windows_sys::Win32::Foundation::HWND;
    if h.is_null() {
        return;
    }
    // SAFETY: `h` is our own window, alive while the UI runs.
    unsafe {
        if IsIconic(h) != 0 {
            ShowWindow(h, SW_RESTORE);
        }
        SetForegroundWindow(h);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_place_round_trips() {
        let p = super::parse_place("-8,40,1600,960,1").expect("parsed");
        assert_eq!((p.x, p.y, p.width, p.height, p.maximized), (-8, 40, 1600, 960, true));
        assert!(!super::parse_place("1,2,3,4,0").unwrap().maximized);
        assert!(super::parse_place("1,2,3").is_none());
        assert!(super::parse_place("a,2,3,4,0").is_none());
    }
}

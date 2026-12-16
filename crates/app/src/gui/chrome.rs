//! The window's frame, laid out like the Files app: tabs along the top, a
//! toolbar with back/forward/up, the address bar and search, the sidebar on
//! the left, and the Home page.
//!
//! Every tab holds one pane, or two side by side, and each pane is a place
//! (Home, a folder, or one of the backup pages) with its own history.
//! `App::tab` is always the active pane's page, so code that switches pages
//! by setting it keeps working. To draw the other pane it is made the
//! active one for a moment (`split_view`).

use std::path::Path;

use btu_scan::{drives, human_bytes};
use btu_shell::Known;
use egui::{self, Color32, Key, Rect, RichText, Sense, Stroke, vec2};

use super::explorer::{self, folder_title};
use super::style::{self, ACCENT, ACCENT_BG, BG, BORDER, FIELD, HOVER, MUTED, NAV, SURFACE, TEXT, icon};
use super::{App, Tab, commander, job_health, now_secs, tags, tree};
use crate::settings::{Layout, SavedTab, Session, SideSection, ToolButton};

/// Where a tab is.
#[derive(Clone, Debug)]
pub(super) enum Place {
    Page(Tab),
    Folder(String),
}

impl PartialEq for Place {
    fn eq(&self, o: &Place) -> bool {
        match (self, o) {
            (Place::Page(a), Place::Page(b)) => a == b,
            (Place::Folder(a), Place::Folder(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        }
    }
}

/// One side of a tab.
pub struct Pane {
    pub(super) page: Tab,
    pub ex: explorer::View,
    back: Vec<Place>,
    fwd: Vec<Place>,
    last: Option<Place>,
    /// The sidebar root (pinned folder or drive) this pane is browsed
    /// under: its folder is opened, highlighted and scrolled to there, not
    /// in another copy (Downloads shows under Pinned and under its drive).
    tree_root: String,
}

pub struct BTab {
    /// One pane, or two side by side.
    pub panes: Vec<Pane>,
    pub active: usize,
    /// How much of the width the left pane takes.
    split: f32,
    /// Pinned to the left of the strip: no close button, kept there.
    pub pinned: bool,
    /// A name given to it ("" for its place's own).
    pub name: String,
}

impl BTab {
    pub(super) fn new(place: Place) -> BTab {
        BTab {
            panes: vec![Pane::new(place)],
            active: 0,
            split: 0.5,
            pinned: false,
            name: String::new(),
        }
    }
}

impl App {
    /// The active pane of the current tab.
    pub fn pane(&self) -> &Pane {
        let t = &self.tabs[self.cur];
        &t.panes[t.active]
    }

    pub fn pane_mut(&mut self) -> &mut Pane {
        let t = &mut self.tabs[self.cur];
        &mut t.panes[t.active]
    }
}

impl Pane {
    /// Whether this pane can go back and forward.
    pub fn can_nav(&self) -> (bool, bool) {
        (!self.back.is_empty(), !self.fwd.is_empty())
    }

    pub(super) fn new(place: Place) -> Pane {
        match place {
            Place::Page(t) => Pane {
                page: t,
                ex: explorer::View::default(),
                back: Vec::new(),
                fwd: Vec::new(),
                last: None,
                tree_root: String::new(),
            },
            Place::Folder(d) => Pane {
                page: Tab::Files,
                ex: explorer::View::at(&d),
                back: Vec::new(),
                fwd: Vec::new(),
                last: None,
                tree_root: String::new(),
            },
        }
    }

    /// The same, browsed under `root` (see [`Pane::tree_root`]).
    fn under(place: Place, root: String) -> Pane {
        Pane { tree_root: root, ..Pane::new(place) }
    }
}

/// The root a pane or tab opened from here is browsed under: the sidebar
/// root it was opened from, else the one this pane is browsed under.
fn root_for_new(app: &mut App) -> String {
    app.tree_pick.take().unwrap_or_else(|| app.pane().tree_root.clone())
}

/// Pages that live in the sidebar, by section.
const BACKUP_PAGES: [(Tab, &str, &str); 8] = [
    (Tab::Dashboard, icon::SHIELD, "Backups"),
    (Tab::Commander, icon::DRIVE, "Backup commander"),
    (Tab::Jobs, icon::LIBRARY, "Jobs"),
    (Tab::Schedule, icon::CALENDAR, "Schedule"),
    (Tab::Restore, icon::HISTORY, "Restore"),
    (Tab::Destinations, icon::DISC, "Destinations"),
    (Tab::Skip, icon::BLOCK, "Shared exclusions"),
    (Tab::Log, icon::LIST, "Log"),
];
const TOOL_PAGES: [(Tab, &str, &str); 2] = [(Tab::Map, icon::LAYERS, "PC map"), (Tab::Clean, icon::BROOM, "Cleanup")];

fn page_info(t: Tab) -> (&'static str, &'static str, Option<&'static str>) {
    if t == Tab::Home {
        return (icon::HOME, "Home", None);
    }
    if t == Tab::Settings {
        return (icon::SETTINGS, "Settings", None);
    }
    if let Some((_, ic, n)) = BACKUP_PAGES.iter().find(|p| p.0 == t) {
        return (ic, n, Some("Backup"));
    }
    if let Some((_, ic, n)) = TOOL_PAGES.iter().find(|p| p.0 == t) {
        return (ic, n, Some("Tools"));
    }
    (icon::FOLDER, "Files", None)
}

/// Names for pages in the saved session (`page:<name>`).
const PAGE_NAMES: [(Tab, &str); 12] = [
    (Tab::Home, "home"),
    (Tab::Dashboard, "backups"),
    (Tab::Commander, "commander"),
    (Tab::Jobs, "jobs"),
    (Tab::Schedule, "schedule"),
    (Tab::Restore, "restore"),
    (Tab::Destinations, "destinations"),
    (Tab::Skip, "exclusions"),
    (Tab::Log, "log"),
    (Tab::Map, "map"),
    (Tab::Clean, "cleanup"),
    (Tab::Settings, "settings"),
];

fn place_text(p: &Place) -> String {
    match p {
        Place::Folder(d) => d.clone(),
        Place::Page(t) => format!("page:{}", PAGE_NAMES.iter().find(|x| x.0 == *t).map_or("home", |x| x.1)),
    }
}

/// A saved place; a folder that is gone now opens Home instead.
fn place_from(s: &str) -> Place {
    if let Some(name) = s.strip_prefix("page:") {
        return Place::Page(PAGE_NAMES.iter().find(|x| x.1 == name).map_or(Tab::Home, |x| x.0));
    }
    if let Some(id) = tags::view_id(s) {
        return if tags::read(|t| t.get(id).is_some()) { Place::Folder(s.to_string()) } else { Place::Page(Tab::Home) };
    }
    if btu_shell::disk_path(s).is_dir() { Place::Folder(s.to_string()) } else { Place::Page(Tab::Home) }
}

/// The open tabs and panes, to save.
pub fn session(app: &App) -> Session {
    let tabs = app
        .tabs
        .iter()
        .enumerate()
        .map(|(i, t)| SavedTab {
            panes: t
                .panes
                .iter()
                .enumerate()
                .map(|(k, p)| {
                    // The active pane's page is `app.tab`, not yet copied back.
                    let page = if i == app.cur && k == t.active { app.tab } else { p.page };
                    place_text(&if page == Tab::Files { Place::Folder(p.ex.dir.clone()) } else { Place::Page(page) })
                })
                .collect(),
            active: t.active,
            split: t.split,
            roots: t.panes.iter().map(|p| p.tree_root.clone()).collect(),
            pinned: t.pinned,
            name: t.name.clone(),
        })
        .collect();
    Session { tabs, current: app.cur }
}

/// A new window (`btu window`): one tab, on `place` (a folder or
/// `page:<name>`; Home when none or gone).
pub fn open_only(app: &mut App, place: Option<&str>) {
    let p = place.map_or(Place::Page(Tab::Home), place_from);
    app.tabs = vec![BTab::new(p)];
    app.cur = 0;
    app.tab = app.pane().page;
}

/// What tab `i` shows now, as a new window takes it (`place_from`).
fn tab_place(app: &App, i: usize) -> String {
    let t = &app.tabs[i];
    let page = if i == app.cur { app.tab } else { t.panes[t.active].page };
    place_text(&if page == Tab::Files { Place::Folder(t.panes[t.active].ex.dir.clone()) } else { Place::Page(page) })
}

/// Open `place` (a folder or `page:<name>`) in a window of its own.
pub fn new_window(app: &mut App, place: &str) {
    if let Err(e) = super::open_window(&app.store, place) {
        app.toast(e, false);
    }
}

/// Reopen saved tabs and panes in place of the starting Home tab.
pub fn restore_session(app: &mut App, s: &Session) {
    let tabs: Vec<BTab> = s
        .tabs
        .iter()
        .filter(|t| !t.panes.is_empty())
        .map(|t| {
            let panes: Vec<Pane> = t
                .panes
                .iter()
                .take(2)
                .enumerate()
                .map(|(k, p)| Pane::under(place_from(p), t.roots.get(k).cloned().unwrap_or_default()))
                .collect();
            BTab {
                active: t.active.min(panes.len() - 1),
                panes,
                split: if t.split.is_finite() { t.split.clamp(0.2, 0.8) } else { 0.5 },
                pinned: t.pinned,
                name: t.name.clone(),
            }
        })
        .collect();
    if tabs.is_empty() {
        return;
    }
    let mut tabs = tabs;
    // Pinned tabs come first.
    let cur = s.current.min(tabs.len() - 1);
    let mut order: Vec<usize> = (0..tabs.len()).collect();
    order.sort_by_key(|&k| !tabs[k].pinned);
    app.cur = order.iter().position(|&k| k == cur).unwrap_or(0);
    let mut slots: Vec<Option<BTab>> = tabs.drain(..).map(Some).collect();
    app.tabs = order.into_iter().filter_map(|k| slots[k].take()).collect();
    app.tab = app.pane().page;
    app.tab_rename = None;
    app.address_edit = None;
}

/// Where things sit now, to save: the sidebar's width, the split for new
/// panes, the sidebar tree and its folded sections.
pub fn layout(app: &App) -> Layout {
    let mut closed: Vec<String> = app.collapsed.iter().cloned().collect();
    closed.sort();
    Layout {
        sidebar_w: app.sidebar_w.round(),
        split: app.settings.layout.split,
        tree_open: app.tree.open_paths(),
        closed,
    }
}

/// Put things back where the saved layout has them.
pub fn restore_layout(app: &mut App) {
    let l = app.settings.layout.clone();
    app.sidebar_w = l.sidebar_w;
    app.tree.set_open(&l.tree_open);
    app.collapsed = l.closed.into_iter().collect();
}

/// Every folder view and the layout back to how they start.
pub fn reset_layout(app: &mut App) {
    app.settings.reset_views();
    app.layout_gen += 1;
    for t in &mut app.tabs {
        t.split = app.settings.layout.split;
    }
    // Opened down to the folder shown again, from scratch.
    app.tree_at.clear();
    restore_layout(app);
    app.save_settings();
}

pub(super) fn current(app: &App) -> Place {
    if app.tab == Tab::Files {
        Place::Folder(app.pane().ex.dir.clone())
    } else {
        Place::Page(app.tab)
    }
}

/// Show `p`. A pinned tab keeps its place: anything else it is sent to
/// (a page or another folder) opens in a new tab right next to it.
fn go(app: &mut App, p: Place) {
    if app.tabs[app.cur].pinned && current(app) != p {
        insert_tab(app, p, app.cur + 1, false);
        return;
    }
    go_here(app, p);
}

/// Show page `t` (a pinned tab opens it in a new tab next to it).
pub(super) fn open_page(app: &mut App, t: Tab) {
    go(app, Place::Page(t));
}

/// Show `p` in the tab in use, pinned or not (back and forward).
fn go_here(app: &mut App, p: Place) {
    match p {
        Place::Page(t) => app.tab = t,
        Place::Folder(d) => {
            app.tab = Tab::Files;
            app.pane_mut().ex.navigate(&d);
        }
    }
}

/// End of a frame: wherever the tab went, remember where it came from.
pub fn track(app: &mut App) {
    // A pinned tab keeps its place: whatever sent it elsewhere (a page's own
    // button, a menu) gets a new tab next to it instead.
    if app.tabs[app.cur].pinned
        && let Some(l) = app.pane().last.clone()
        && l != current(app)
        // Its folder deleted, it moved up by itself: let it.
        && !matches!(&l, Place::Folder(d) if !std::path::Path::new(d).exists())
    {
        let now = current(app);
        go_here(app, l);
        insert_tab(app, now, app.cur + 1, false);
    }
    let now = current(app);
    let page = app.tab;
    let started = app.perf.frames > 1;
    let t = app.pane_mut();
    t.page = page;
    // A folder newly shown (not the ones put back at start) goes in the
    // history.
    let fresh = match &t.last {
        Some(l) => *l != now,
        None => started,
    };
    if fresh && let Place::Folder(d) = &now {
        let d = d.clone();
        app.record(crate::history::Entry::new(0, crate::history::Kind::Folder, d, None, true));
    }
    let t = app.pane_mut();
    match &t.last {
        Some(l) if *l == now => {}
        Some(l) => {
            let l = l.clone();
            t.back.push(l);
            if t.back.len() > 100 {
                t.back.remove(0);
            }
            t.fwd.clear();
            t.last = Some(now);
        }
        None => t.last = Some(now),
    }
}

pub fn back(app: &mut App) {
    let now = current(app);
    let t = app.pane_mut();
    if let Some(p) = t.back.pop() {
        t.fwd.push(now);
        t.last = Some(p.clone());
        if let Place::Folder(d) = &p {
            app.record(crate::history::Entry::new(0, crate::history::Kind::Folder, d.clone(), None, true));
        }
        go_here(app, p);
    }
}

pub fn forward(app: &mut App) {
    let now = current(app);
    let t = app.pane_mut();
    if let Some(p) = t.fwd.pop() {
        t.back.push(now);
        t.last = Some(p.clone());
        if let Place::Folder(d) = &p {
            app.record(crate::history::Entry::new(0, crate::history::Kind::Folder, d.clone(), None, true));
        }
        go_here(app, p);
    }
}

pub fn up(app: &mut App) {
    if app.tab == Tab::Files
        && let Some(p) = app.pane().ex.parent()
    {
        go(app, Place::Folder(p));
    } else if app.tab != Tab::Home {
        go(app, Place::Page(Tab::Home));
    }
}

/// Open a folder here or in a new tab. A pinned tab keeps its folder: what
/// it opens goes in a new tab right next to it.
pub fn open_folder(app: &mut App, dir: &str, new_tab: bool) {
    let place = Place::Folder(dir.to_string());
    if app.tabs[app.cur].pinned && current(app) != place {
        insert_tab(app, place, app.cur + 1, false);
    } else if new_tab {
        new(app, place, false);
    } else {
        go(app, place);
    }
}

/// Open a page (or folder) in a new tab, switching to it unless `behind`.
pub(super) fn new(app: &mut App, p: Place, behind: bool) {
    new_at(app, p, app.cur + 1, behind);
}

/// Open a page (or folder) in a new tab at `at` (after the pinned tabs,
/// clamped to the end), switching to it unless `behind`.
pub(super) fn new_at(app: &mut App, p: Place, at: usize, behind: bool) {
    let pinned = app.tabs.iter().filter(|t| t.pinned).count();
    insert_tab(app, p, at.max(pinned), behind);
}

/// Open a page (or folder) in a new tab at `at` (clamped to the end), even
/// among the pinned tabs, switching to it unless `behind`.
fn insert_tab(app: &mut App, p: Place, at: usize, behind: bool) {
    let mut t = BTab::new(p);
    t.panes[0].tree_root = root_for_new(app);
    let at = at.min(app.tabs.len());
    app.tabs.insert(at, t);
    if at <= app.cur {
        // The tab in use moved one along.
        app.cur += 1;
    }
    if !behind {
        switch(app, at);
    }
}

pub fn switch(app: &mut App, i: usize) {
    if i >= app.tabs.len() || i == app.cur {
        return;
    }
    let page = app.tab;
    app.pane_mut().page = page;
    app.cur = i;
    app.tab = app.pane().page;
    app.address_edit = None;
}

/// Make pane `k` of the current tab the active one (no other effects).
fn set_active(app: &mut App, k: usize) {
    let page = app.tab;
    app.pane_mut().page = page;
    app.tabs[app.cur].active = k;
    app.tab = app.pane().page;
}

/// Make pane `k` the one the toolbar and keyboard work on.
pub fn activate(app: &mut App, k: usize) {
    if k != app.tabs[app.cur].active && k < app.tabs[app.cur].panes.len() {
        set_active(app, k);
        app.address_edit = None;
    }
}

/// Split the tab into two panes (the new one opens where this one is), or
/// close the active pane if it is split already.
pub fn toggle_split(app: &mut App) {
    if app.tabs[app.cur].panes.len() > 1 {
        close_pane(app);
        return;
    }
    let here = current(app);
    let root = app.pane().tree_root.clone();
    app.tabs[app.cur].panes.push(Pane::under(here, root));
    app.tabs[app.cur].split = app.settings.layout.split;
    activate(app, 1);
}

pub fn close_pane(app: &mut App) {
    let t = &mut app.tabs[app.cur];
    if t.panes.len() < 2 {
        return;
    }
    t.panes.remove(t.active);
    t.active = 0;
    app.tab = app.pane().page;
    app.address_edit = None;
}

/// Show `dir` in the other pane, splitting the tab first if needed.
pub fn show_in_other_pane(app: &mut App, dir: &str) {
    let root = root_for_new(app);
    let t = &mut app.tabs[app.cur];
    if t.panes.len() < 2 {
        t.panes.push(Pane::under(Place::Folder(dir.to_string()), root));
        t.split = app.settings.layout.split;
    } else {
        let other = 1 - t.active;
        t.panes[other].page = Tab::Files;
        t.panes[other].ex.navigate(dir);
        t.panes[other].tree_root = root;
    }
}

/// Both panes of a split tab side by side, with a bar between them to
/// drag. Clicking in a pane makes it the active one.
pub fn split_view(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let full = ui.available_rect_before_wrap();
    let cur = app.cur;
    let x = full.left() + full.width() * app.tabs[cur].split;
    let rects = [
        Rect::from_min_max(full.min, egui::pos2(x - 2.0, full.bottom())),
        Rect::from_min_max(egui::pos2(x + 2.0, full.top()), full.max),
    ];
    let pressed = ctx.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten());
    if let Some(p) = pressed
        && let Some(k) = rects.iter().position(|r| r.contains(p))
    {
        activate(app, k);
    }
    let bar = Rect::from_min_max(egui::pos2(x - 3.0, full.top()), egui::pos2(x + 3.0, full.bottom()));
    let r = ui.interact(bar, egui::Id::unique(("pane_splitter", cur)), Sense::drag());
    if r.hovered() || r.dragged() {
        ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    if r.dragged()
        && let Some(p) = r.interact_pointer_pos()
    {
        app.tabs[cur].split = ((p.x - full.left()) / full.width()).clamp(0.2, 0.8);
        // New splits start where this one was left.
        app.settings.layout.split = (app.tabs[cur].split * 1000.0).round() / 1000.0;
    }
    ui.painter().vline(x, full.y_range(), Stroke::new(1.0, if r.hovered() { ACCENT() } else { BORDER() }));

    let real = app.tabs[cur].active;
    for (k, rect) in rects.into_iter().enumerate() {
        set_active(app, k);
        app.pane_focus = k == real;
        let inner = rect - app.page_frame(ctx).inner_margin;
        let mut child = ui.new_child(egui::UiBuilder::new().id_salt(("pane", cur, k)).max_rect(inner).layout(egui::Layout::top_down(egui::Align::Min)));
        child.set_clip_rect(rect);
        app.page(&mut child, ctx);
        if k != real {
            // Dim the pane the keyboard isn't in, as Files does.
            ui.painter().rect_filled(rect, 0, style::DIM());
        }
    }
    set_active(app, real);
    app.pane_focus = true;
    ui.painter().rect_stroke(rects[real], 0, Stroke::new(1.0, ACCENT().gamma_multiply(0.5)), egui::StrokeKind::Inside);
}

pub fn close(app: &mut App, i: usize) {
    app.tab_rename = None;
    if app.tabs.len() == 1 {
        app.tabs[0] = BTab::new(Place::Page(Tab::Home));
        app.tab = Tab::Home;
        return;
    }
    let page = app.tab;
    app.pane_mut().page = page;
    app.tabs.remove(i);
    if app.cur >= app.tabs.len() || app.cur > i {
        app.cur = app.cur.saturating_sub(1).min(app.tabs.len() - 1);
    }
    app.tab = app.pane().page;
}

/// A tab's title, the folder it shows and its glyph. `drive`: a folder's
/// title says which drive it is on ("Documents (C:)").
fn tab_label(t: &BTab, page: Tab, drive: bool) -> (String, Option<String>, &'static str) {
    let (title, path, ic) = if page == Tab::Files {
        let ex = &t.panes[t.active].ex;
        let mut title = ex.title();
        // A drive's own title has its letter already.
        if drive
            && Path::new(&ex.dir).file_name().is_some()
            && let Some(d) = drive_of(&ex.dir)
        {
            title = format!("{title} ({d})");
        }
        (title, Some(ex.dir.clone()), icon::FOLDER)
    } else {
        let (ic, name, _) = page_info(page);
        (name.to_string(), None, ic)
    };
    (if t.name.is_empty() { title } else { t.name.clone() }, path, ic)
}

/// `C:` for a path on drive C, `None` for a network path.
fn drive_of(dir: &str) -> Option<String> {
    let mut c = dir.chars();
    match (c.next(), c.next()) {
        (Some(l), Some(':')) if l.is_ascii_alphabetic() => Some(format!("{}:", l.to_ascii_uppercase())),
        _ => None,
    }
}

/// What a tab's right-click menu asked for.
enum TabCmd {
    Duplicate(usize),
    NewWindow(usize),
    Close(usize),
    CloseOthers(usize),
    CloseRight(usize),
    Pin(usize, bool),
    Rename(usize),
    DriveNames,
    /// Dragged from one place in the strip to another (see [`move_tab`]).
    Move(usize, usize),
}

/// Move tab `from` to `to` (an index once it is taken out), keeping the
/// one in use in front.
fn move_tab(app: &mut App, from: usize, to: usize) {
    let t = app.tabs.remove(from);
    let to = to.min(app.tabs.len());
    app.tabs.insert(to, t);
    let c = app.cur;
    app.cur = if c == from {
        to
    } else if from < c && to >= c {
        c - 1
    } else if from > c && to <= c {
        c + 1
    } else {
        c
    };
}

/// Pin tab `i` (after the other pinned ones) or unpin it (just after them).
pub fn pin_tab(app: &mut App, i: usize, on: bool) {
    if i >= app.tabs.len() {
        return;
    }
    app.tabs[i].pinned = on;
    if !on {
        app.tabs[i].name.clear();
    }
    let others = app.tabs.iter().enumerate().filter(|(k, t)| *k != i && t.pinned).count();
    move_tab(app, i, others);
    app.tab_rename = None;
}

/// Keep only the tabs `keep` says (by index); the one in use stays in front
/// if kept, else tab `fallback` (which must be kept) comes to the front.
fn keep_tabs(app: &mut App, keep: impl Fn(usize, &BTab) -> bool, fallback: usize) {
    let page = app.tab;
    app.pane_mut().page = page;
    let kept: Vec<bool> = app.tabs.iter().enumerate().map(|(k, t)| keep(k, t)).collect();
    let new_index = |k: usize| kept[..k].iter().filter(|&&x| x).count();
    let cur = if kept[app.cur] { new_index(app.cur) } else { new_index(fallback) };
    let mut k = 0;
    app.tabs.retain(|_| {
        let x = kept[k];
        k += 1;
        x
    });
    app.cur = cur.min(app.tabs.len() - 1);
    app.tab = app.pane().page;
    app.address_edit = None;
    app.tab_rename = None;
}

/// Close every tab but `i` and the pinned ones.
pub fn close_others(app: &mut App, i: usize) {
    if i < app.tabs.len() {
        keep_tabs(app, |k, t| k == i || t.pinned, i);
    }
}

/// Close the tabs right of `i`, but pinned ones.
pub fn close_right(app: &mut App, i: usize) {
    if i < app.tabs.len() {
        keep_tabs(app, |k, t| k <= i || t.pinned, i);
    }
}

/// Keys that work anywhere in the window.
pub fn keys(app: &mut App, ctx: &egui::Context) {
    let typing = ctx.egui_wants_keyboard_input();
    let (events, back_btn, fwd_btn) = ctx.input(|i| {
        (
            i.events.clone(),
            i.pointer.button_pressed(egui::PointerButton::Extra1),
            i.pointer.button_pressed(egui::PointerButton::Extra2),
        )
    });
    if back_btn {
        back(app);
    }
    if fwd_btn {
        forward(app);
    }
    for e in events {
        let egui::Event::Key { key, pressed: true, modifiers: m, .. } = e else { continue };
        match key {
            Key::T if m.command => new(app, Place::Page(Tab::Home), false),
            // A new window on what this one shows, as in Explorer.
            Key::N if m.command && !m.shift && !m.alt => {
                let p = tab_place(app, app.cur);
                new_window(app, &p);
            }
            Key::W if m.command && m.shift => close_pane(app),
            Key::W if m.command => close(app, app.cur),
            Key::Equals | Key::Plus if m.alt && m.shift => {
                if app.tabs[app.cur].panes.len() < 2 {
                    toggle_split(app);
                }
            }
            Key::Tab if m.command => {
                let n = app.tabs.len();
                let i = if m.shift { (app.cur + n - 1) % n } else { (app.cur + 1) % n };
                switch(app, i);
            }
            Key::L if m.command => app.address_edit = Some(address_text(app)),
            Key::D if m.alt => app.address_edit = Some(address_text(app)),
            Key::F if m.command && app.tab == Tab::Files => app.search_focus = true,
            Key::ArrowLeft if m.alt => back(app),
            Key::ArrowRight if m.alt => forward(app),
            Key::ArrowUp if m.alt => up(app),
            Key::Backspace if !typing && app.tab == Tab::Files => back(app),
            _ => {}
        }
    }
}

/// Height of the tab strip, which is also the window's title bar.
const STRIP: f32 = 40.0;
/// Width of each window button (minimize, maximize, close).
const WIN_BUTTON: f32 = 46.0;

/// The tab strip along the top of the window. It is the title bar too: the
/// space around the tabs drags the window, and the window buttons sit at
/// its right end.
pub fn tab_strip(app: &mut App, ui: &mut egui::Ui) {
    egui::Panel::top("tabs")
        .exact_size(STRIP)
        .frame(egui::Frame::new().fill(NAV()))
        .show(ui, |ui| {
            let full = ui.max_rect();
            let mut hot = Vec::new();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.add_space(8.0);
                let n = app.tabs.len();
                // Keep some title bar free to drag the window by.
                let room = ui.available_width() - 40.0 - 3.0 * WIN_BUTTON - 56.0;
                let drive = app.settings.tab_drive;
                // Pinned tabs are as wide as their title (icon, text, pin);
                // the others share what is left.
                let font = egui::FontId::proportional(12.5);
                let widths: Vec<Option<f32>> = (0..n)
                    .map(|i| {
                        if !app.tabs[i].pinned {
                            return None;
                        }
                        let page = if i == app.cur { app.tab } else { app.tabs[i].panes[app.tabs[i].active].page };
                        let (title, _, _) = tab_label(&app.tabs[i], page, drive);
                        let text = ui.painter().layout_no_wrap(title, font.clone(), TEXT()).size().x;
                        let renaming = app.tab_rename.as_ref().is_some_and(|(k, _)| *k == i);
                        let min: f32 = if renaming { 160.0 } else { 0.0 };
                        Some((34.0 + text.ceil() + 30.0).clamp(min.max(70.0), 320.0))
                    })
                    .collect();
                let fixed: f32 = widths.iter().flatten().sum::<f32>() + 2.0 * n as f32;
                let rest = widths.iter().filter(|w| w.is_none()).count().max(1);
                let w = ((room - fixed) / rest as f32).clamp(90.0, 240.0);
                let mut switch_to = None;
                let mut cmd = None;
                // Tab being dragged, and the one let go of; each tab's slot.
                let (mut dragging, mut dropped) = (None, None);
                let mut slots = Vec::with_capacity(n);
                for i in 0..n {
                    let page = if i == app.cur { app.tab } else { app.tabs[i].panes[app.tabs[i].active].page };
                    let (title, path, ic) = tab_label(&app.tabs[i], page, drive);
                    let pinned = app.tabs[i].pinned;
                    let active = i == app.cur;
                    let (slot, _) = ui.allocate_exact_size(vec2(widths[i].unwrap_or(w), STRIP), Sense::hover());
                    slots.push(slot);
                    let rect = Rect::from_min_max(slot.left_top() + vec2(0.0, 6.0), slot.right_bottom());
                    let r = ui.interact(rect, egui::Id::unique(("tab", i)), Sense::click_and_drag());
                    hot.push(rect);
                    if r.dragged() {
                        dragging = Some(i);
                    }
                    if r.drag_stopped() {
                        dropped = Some(i);
                    }
                    let p = ui.painter();
                    let rounding = egui::CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 };
                    if active {
                        p.rect_filled(rect, rounding, BG());
                    } else if r.hovered() {
                        p.rect_filled(rect.shrink2(vec2(0.0, 3.0)), 6, SURFACE());
                    }
                    let ir = Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), vec2(16.0, 16.0));
                    match &path {
                        Some(d) if tags::is_view(d) => tags::paint_glyph(p, ir, tags::view_color(d).unwrap_or(MUTED())),
                        Some(d) => app.icons.paint(p, ir, d, true, true),
                        None => {
                            p.text(ir.center(), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(14.0), if active { ACCENT() } else { MUTED() });
                        }
                    }
                    let close_r = Rect::from_center_size(rect.right_center() - vec2(16.0, 0.0), vec2(22.0, 22.0));
                    let text_r = Rect::from_min_max(rect.left_top() + vec2(34.0, 0.0), egui::pos2(close_r.left() - 2.0, rect.bottom()));
                    let col = if active { TEXT() } else { MUTED() };
                    let renaming = app.tab_rename.as_ref().is_some_and(|(k, _)| *k == i);
                    if renaming {
                        rename_tab(app, ui, i, text_r);
                    } else {
                        let g = ui.painter().layout_no_wrap(title.clone(), font.clone(), col);
                        ui.painter().with_clip_rect(text_r).galley(egui::pos2(text_r.left(), rect.center().y - g.size().y / 2.0), g, col);
                    }
                    if pinned {
                        // Pinned: a pin where the close button would be.
                        ui.painter().text(close_r.center(), egui::Align2::CENTER_CENTER, icon::PIN, egui::FontId::proportional(11.0), MUTED());
                    } else {
                        let cr = ui.interact(close_r, egui::Id::unique(("tab_close", i)), Sense::click());
                        if active || r.hovered() || cr.hovered() {
                            if cr.hovered() {
                                ui.painter().rect_filled(close_r, 4, HOVER());
                            }
                            ui.painter().text(close_r.center(), egui::Align2::CENTER_CENTER, icon::CLOSE, egui::FontId::proportional(10.0), MUTED());
                        }
                        if cr.clicked() || r.middle_clicked() {
                            cmd = Some(TabCmd::Close(i));
                        }
                    }
                    if r.clicked() && cmd.is_none() {
                        switch_to = Some(i);
                    }
                    if r.double_clicked() && pinned {
                        cmd = Some(TabCmd::Rename(i));
                    }
                    let r = r.on_hover_text(path.unwrap_or(title));
                    r.context_menu(|ui| {
                        ui.set_min_width(200.0);
                        let mut item = |ui: &mut egui::Ui, ic: &str, text: &str, c: TabCmd| {
                            if ui.button(format!("{ic}   {text}")).clicked() {
                                cmd = Some(c);
                                ui.close();
                            }
                        };
                        if pinned {
                            item(ui, icon::UNPIN, "Unpin tab", TabCmd::Pin(i, false));
                            item(ui, icon::RENAME, "Rename tab", TabCmd::Rename(i));
                        } else {
                            item(ui, icon::PIN, "Pin tab", TabCmd::Pin(i, true));
                        }
                        item(ui, icon::COPY, "Duplicate tab", TabCmd::Duplicate(i));
                        item(ui, icon::NEW_WINDOW, "Open in new window", TabCmd::NewWindow(i));
                        ui.separator();
                        item(ui, icon::CLOSE, "Close tab", TabCmd::Close(i));
                        item(ui, icon::CLOSE, "Close other tabs", TabCmd::CloseOthers(i));
                        item(ui, icon::CLOSE, "Close tabs to the right", TabCmd::CloseRight(i));
                        ui.separator();
                        let mut on = drive;
                        if ui.checkbox(&mut on, "Show the drive in tab names").clicked() {
                            cmd = Some(TabCmd::DriveNames);
                            ui.close();
                        }
                    });
                }
                if let Some(from) = dragging.or(dropped)
                    && let Some(x) = ui.input(|i| i.pointer.latest_pos()).map(|p| p.x)
                {
                    let to = drop_slot(&app.tabs, &slots, from, x);
                    if dropped.is_some() {
                        if to != from {
                            cmd = Some(TabCmd::Move(from, to));
                        }
                    } else {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                        if to != from {
                            // A bar where it will go.
                            let lx = if to > from { slots[to].right() + 1.0 } else { slots[to].left() - 1.0 };
                            ui.painter().vline(lx, slots[to].top() + 10.0..=slots[to].bottom() - 4.0, Stroke::new(2.0, ACCENT()));
                        }
                    }
                }
                let (slot, _) = ui.allocate_exact_size(vec2(32.0, STRIP), Sense::hover());
                let rect = Rect::from_center_size(slot.center() + vec2(0.0, 3.0), vec2(32.0, 30.0));
                let r = ui.interact(rect, egui::Id::unique("tab_new"), Sense::click());
                hot.push(rect);
                if r.hovered() {
                    ui.painter().rect_filled(rect, 6, SURFACE());
                }
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, icon::ADD, egui::FontId::proportional(13.0), MUTED());
                if r.on_hover_text("New tab (Ctrl+T)").clicked() {
                    new(app, Place::Page(Tab::Home), false);
                }
                if let Some(c) = cmd {
                    tab_cmd(app, c);
                } else if let Some(i) = switch_to {
                    switch(app, i);
                }
            });
            window_buttons(ui, full, &mut hot);
        });
}

fn tab_cmd(app: &mut App, c: TabCmd) {
    match c {
        TabCmd::Close(i) => close(app, i),
        TabCmd::CloseOthers(i) => close_others(app, i),
        TabCmd::CloseRight(i) => close_right(app, i),
        TabCmd::Pin(i, on) => pin_tab(app, i, on),
        TabCmd::Rename(i) => {
            let page = if i == app.cur { app.tab } else { app.tabs[i].panes[app.tabs[i].active].page };
            let (title, _, _) = tab_label(&app.tabs[i], page, app.settings.tab_drive);
            app.tab_rename = Some((i, title));
        }
        TabCmd::NewWindow(i) => {
            let p = tab_place(app, i);
            new_window(app, &p);
        }
        TabCmd::Duplicate(i) => {
            let page = if i == app.cur { app.tab } else { app.tabs[i].panes[app.tabs[i].active].page };
            let t = &app.tabs[i];
            let pl = if page == Tab::Files { Place::Folder(t.panes[t.active].ex.dir.clone()) } else { Place::Page(page) };
            let pinned = app.tabs.iter().filter(|t| t.pinned).count();
            let at = (i + 1).max(pinned);
            app.tabs.insert(at, BTab::new(pl));
            if app.cur >= at {
                app.cur += 1;
            }
            app.tab_rename = None;
        }
        TabCmd::DriveNames => {
            app.settings.tab_drive = !app.settings.tab_drive;
            app.save_settings();
        }
        TabCmd::Move(from, to) => {
            move_tab(app, from, to);
            app.tab_rename = None;
        }
    }
}

/// Where tab `from`, dragged to `x` along the strip (its tabs in `slots`),
/// goes: the index it takes once moved. Pinned tabs stay among the pinned
/// ones at the left, the others after them.
fn drop_slot(tabs: &[BTab], slots: &[Rect], from: usize, x: f32) -> usize {
    let pinned = tabs.iter().filter(|t| t.pinned).count();
    let (lo, hi) = if tabs[from].pinned { (0, pinned.max(1) - 1) } else { (pinned, tabs.len() - 1) };
    // The tabs it is past, not counting itself.
    let past = slots.iter().enumerate().filter(|(k, s)| *k != from && s.center().x < x).count();
    past.clamp(lo, hi)
}

/// The text box renaming pinned tab `i`: Enter keeps the name (an empty
/// one goes back to the place's own), Esc drops it.
fn rename_tab(app: &mut App, ui: &mut egui::Ui, i: usize, at: Rect) {
    let Some((_, text)) = app.tab_rename.as_mut() else { return };
    let id = egui::Id::unique(("tab_rename", i));
    let r = ui.put(
        Rect::from_center_size(at.center(), vec2(at.width(), 22.0)),
        egui::TextEdit::singleline(text).id(id).font(egui::FontId::proportional(12.5)).margin(vec2(4.0, 2.0)),
    );
    if !r.has_focus() && !r.lost_focus() {
        // Just started: take the keyboard, with the whole name selected.
        r.request_focus();
        if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
            let n = text.chars().count();
            st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(n))));
            st.store(ui.ctx(), id);
        }
        return;
    }
    let esc = ui.input(|inp| inp.key_pressed(Key::Escape));
    if esc || r.lost_focus() {
        let name = text.trim().to_string();
        app.tab_rename = None;
        if !esc && let Some(t) = app.tabs.get_mut(i) {
            t.name = name;
        }
    }
}

/// Minimize, maximize and close at the strip's right end. Maximize is
/// Windows' own as far as the pointer goes (for its snap layouts), so its
/// hover and click come from `btu_shell::caption`.
fn window_buttons(ui: &mut egui::Ui, full: Rect, hot: &mut Vec<Rect>) {
    let ctx = ui.ctx().clone();
    let maxed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let at = |k: f32| Rect::from_min_size(egui::pos2(full.right() - WIN_BUTTON * (3.0 - k), full.top()), vec2(WIN_BUTTON, STRIP));
    let (min_r, max_r, close_r) = (at(0.0), at(1.0), at(2.0));
    let glyph = |rect: Rect, g: &str, col: Color32| {
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, g, egui::FontId::proportional(10.0), col);
    };

    let r = ui.interact(min_r, egui::Id::unique("win_min"), Sense::click());
    if r.hovered() {
        ui.painter().rect_filled(min_r, 0, if r.is_pointer_button_down_on() { HOVER() } else { SURFACE() });
    }
    glyph(min_r, icon::MINIMIZE, TEXT());
    if r.clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }

    if btu_shell::caption::max_hovered() {
        ui.painter().rect_filled(max_r, 0, if btu_shell::caption::max_pressed() { HOVER() } else { SURFACE() });
    }
    glyph(max_r, if maxed { icon::RESTORE } else { icon::MAXIMIZE }, TEXT());

    let r = ui.interact(close_r, egui::Id::unique("win_close"), Sense::click());
    let red = Color32::from_rgb(196, 43, 28);
    if r.hovered() {
        ui.painter().rect_filled(close_r, 0, if r.is_pointer_button_down_on() { red.gamma_multiply(0.8) } else { red });
    }
    glyph(close_r, icon::WIN_CLOSE, if r.hovered() { Color32::WHITE } else { TEXT() });
    if r.clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    hot.push(min_r);
    hot.push(close_r);
    let ppp = ctx.pixels_per_point();
    let px = |r: Rect| [(r.left() * ppp).round() as i32, (r.top() * ppp).round() as i32, (r.right() * ppp).round() as i32, (r.bottom() * ppp).round() as i32];
    btu_shell::caption::set_layout((full.bottom() * ppp).round() as i32, px(max_r), hot.iter().map(|&r| px(r)).collect());
}

/// The address bar's text when typing: the folder's path.
fn address_text(app: &App) -> String {
    if app.tab == Tab::Files && !app.pane().ex.is_tag() {
        app.pane().ex.dir.clone()
    } else {
        String::new()
    }
}

/// Breadcrumbs: (label, folder to open) from the drive down.
fn crumbs(dir: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut p = Some(Path::new(dir));
    while let Some(x) = p {
        let s = x.to_string_lossy().into_owned();
        if s.is_empty() {
            break;
        }
        out.push((folder_title(&s), s));
        p = x.parent();
    }
    out.reverse();
    out
}

fn nav_button(ui: &mut egui::Ui, enabled: bool, ic: &str, hover: &str) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(vec2(32.0, 32.0), if enabled { Sense::click() } else { Sense::hover() });
    if enabled && r.hovered() {
        ui.painter().rect_filled(rect, 6, SURFACE());
    }
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(14.0), if enabled { TEXT() } else { MUTED().gamma_multiply(0.5) });
    r.on_hover_text(hover)
}

/// Back, forward, up, refresh, the address bar and search.
pub fn toolbar(app: &mut App, ui: &mut egui::Ui) {
    egui::Panel::top("toolbar")
        .exact_size(46.0)
        .frame(egui::Frame::new().fill(BG()).inner_margin(egui::Margin::symmetric(8, 7)))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                // F5 works wherever the keyboard is (the search box too);
                // the Backup commander takes its own.
                let f5 = app.tab == Tab::Files && ui.input(|i| i.key_pressed(Key::F5));
                if nav_button(ui, app.tab == Tab::Files, icon::REFRESH, "Read the folders shown again (F5)").clicked() || f5 {
                    explorer::refresh_all(app);
                }
                ui.add_space(6.0);
                let search_w = if app.tab == Tab::Files { 260.0 } else { 0.0 };
                let tools: Vec<ToolButton> =
                    if app.recovery { Vec::new() } else { app.settings.toolbar_items().into_iter().filter(|i| i.shown).map(|i| i.button).collect() };
                let tools_w = if tools.is_empty() { 0.0 } else { 6.0 + tools.len() as f32 * 34.0 };
                let addr_w = (ui.available_width() - search_w - 86.0 - tools_w).max(200.0);
                address_bar(app, ui, addr_w);
                if app.tab == Tab::Files {
                    ui.add_space(8.0);
                    search_box(app, ui, search_w);
                }
                ui.add_space(6.0);
                let r = nav_button(ui, true, icon::CAMERA, "Snapshots: save the open tabs and open them again later");
                egui::Popup::menu(&r)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| snapshots_menu(app, ui));
                if !tools.is_empty() {
                    tool_buttons(app, ui, &tools);
                    ui.add_space(6.0);
                }
                let split = app.tabs[app.cur].panes.len() > 1;
                let (ic, hover) = if split {
                    (icon::UNSPLIT, "Close this pane (Ctrl+Shift+W)")
                } else {
                    (icon::SPLIT, "Split into two panes (Alt+Shift+=)")
                };
                if nav_button(ui, true, ic, hover).clicked() {
                    toggle_split(app);
                }
            });
        });
}

/// The page a toolbar button opens; None for Collapse all.
fn tool_page(b: ToolButton) -> Option<Tab> {
    match b {
        ToolButton::Home => Some(Tab::Home),
        ToolButton::Backups => Some(Tab::Dashboard),
        ToolButton::Jobs => Some(Tab::Jobs),
        ToolButton::Commander => Some(Tab::Commander),
        ToolButton::Map => Some(Tab::Map),
        ToolButton::Cleanup => Some(Tab::Clean),
        ToolButton::CollapseAll => None,
    }
}

/// A toolbar button's glyph.
pub(super) fn tool_glyph(b: ToolButton) -> &'static str {
    match tool_page(b) {
        Some(t) => page_info(t).0,
        None => icon::UP_SMALL,
    }
}

/// The toolbar's own buttons, as Settings has them: a click opens the
/// page here, a middle click in a new tab.
fn tool_buttons(app: &mut App, ui: &mut egui::Ui, tools: &[ToolButton]) {
    ui.add_space(6.0);
    for &b in tools {
        let page = tool_page(b);
        let on = page.is_some_and(|t| app.tab == t);
        let hover = match page {
            Some(_) => format!("{} (middle click: in a new tab)", b.title()),
            None => "Collapse all: close every folder in the sidebar and fold away Tools".to_string(),
        };
        let (rect, r) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
        if on {
            ui.painter().rect_filled(rect, 6, ACCENT_BG());
        } else if r.hovered() {
            ui.painter().rect_filled(rect, 6, SURFACE());
        }
        let col = if on { ACCENT() } else { TEXT() };
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, tool_glyph(b), egui::FontId::proportional(14.0), col);
        let r = r.on_hover_text(hover);
        match page {
            Some(t) => {
                if r.clicked() {
                    go(app, Place::Page(t));
                } else if r.middle_clicked() {
                    new(app, Place::Page(t), true);
                }
            }
            None => {
                if r.clicked() {
                    collapse_all(app);
                }
            }
        }
    }
}

/// Close every folder in the sidebar's trees (the Backup commander's
/// too), close the commander's tree and fold away the Tools section.
pub fn collapse_all(app: &mut App) {
    app.tree.close_all();
    app.commander.tree.close_all();
    app.commander.rail_open = false;
    app.collapsed.insert(SideSection::Tools.key().to_string());
}

/// The snapshot button's menu: save the open tabs under a name, and open,
/// overwrite or remove the snapshots saved before.
fn snapshots_menu(app: &mut App, ui: &mut egui::Ui) {
    ui.set_min_width(380.0);
    ui.label(RichText::new("Tab snapshots").family(style::semibold()));
    ui.label(RichText::new("Every tab and pane open now, to open again later.").size(11.5).color(MUTED()));
    ui.add_space(4.0);
    let mut save = false;
    ui.horizontal(|ui| {
        let r = ui.add(egui::TextEdit::singleline(&mut app.snap_name).desired_width(250.0));
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if ui.button(format!("{}  Save", icon::SAVE)).clicked() || enter {
            save = true;
        }
    });
    if save {
        let typed = app.snap_name.trim().to_string();
        let name = if typed.is_empty() {
            (1..).map(|k| format!("Snapshot {k}")).find(|n| !app.settings.snapshots.iter().any(|s| &s.name == n)).unwrap_or_default()
        } else {
            typed
        };
        let snap = crate::settings::TabSnapshot { name: name.clone(), saved: now_secs(), session: session(app) };
        // The same name again replaces the old one.
        match app.settings.snapshots.iter_mut().find(|s| s.name.eq_ignore_ascii_case(&name)) {
            Some(s) => *s = snap,
            None => app.settings.snapshots.push(snap),
        }
        app.snap_name.clear();
        app.save_settings();
        app.toast(format!("Saved the open tabs as '{name}'"), true);
    }
    if app.settings.snapshots.is_empty() {
        return;
    }
    ui.separator();
    let now = now_secs();
    let mut act: Option<(usize, u8)> = None;
    for (k, snap) in app.settings.snapshots.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width(190.0);
                ui.add(egui::Label::new(RichText::new(&snap.name).family(style::semibold())).truncate());
                let tabs = snap.session.tabs.len();
                let what = format!("{tabs} tab{}, saved {}", if tabs == 1 { "" } else { "s" }, btu_core::time::ago(snap.saved, now));
                ui.label(RichText::new(what).size(11.0).color(MUTED()));
            });
            if ui.button("Open").on_hover_text("Close the open tabs and open these instead").clicked() {
                act = Some((k, 0));
            }
            if ui.button("Overwrite").on_hover_text("Save the open tabs in place of these").clicked() {
                act = Some((k, 1));
            }
            if ui.button(icon::DELETE).on_hover_text("Remove this snapshot").clicked() {
                act = Some((k, 2));
            }
        });
    }
    let Some((k, what)) = act else { return };
    let name = app.settings.snapshots[k].name.clone();
    match what {
        0 => {
            let s = app.settings.snapshots[k].session.clone();
            restore_session(app, &s);
            ui.close();
        }
        1 => {
            app.settings.snapshots[k].session = session(app);
            app.settings.snapshots[k].saved = now;
            app.save_settings();
            app.toast(format!("'{name}' now holds the open tabs"), true);
        }
        _ => {
            app.settings.snapshots.remove(k);
            app.save_settings();
            app.toast(format!("Removed '{name}'"), true);
        }
    }
}

fn field_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(FIELD())
        .stroke(Stroke::new(1.0, BORDER()))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(6, 0))
}

fn address_bar(app: &mut App, ui: &mut egui::Ui, width: f32) {
    let h = 32.0;
    if let Some(mut text) = app.address_edit.take() {
        let id = egui::Id::unique("address_edit");
        let r = field_frame()
            .stroke(Stroke::new(1.0, ACCENT()))
            .show(ui, |ui| {
                ui.set_width(width - 14.0);
                ui.set_height(h - 2.0);
                ui.horizontal_centered(|ui| {
                    ui.add_space(4.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut text)
                            .id(id)
                            .frame(egui::Frame::NONE)
                            .font(egui::FontId::proportional(13.0))
                            .align(egui::Align2::LEFT_CENTER)
                            .desired_width(f32::INFINITY),
                    )
                })
                .inner
            })
            .inner;
        if !r.has_focus() && !r.lost_focus() {
            r.request_focus();
            if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
                let n = text.chars().count();
                st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(n))));
                st.store(ui.ctx(), id);
            }
        }
        let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        if r.lost_focus() {
            if enter && !esc {
                go_to_typed(app, &text);
            }
        } else {
            app.address_edit = Some(text);
        }
        return;
    }
    // The whole bar is claimed first so the crumbs, added on top of it, get
    // their own clicks; a click anywhere else on the bar starts editing.
    let (rect, bar) = ui.allocate_exact_size(vec2(width, h), Sense::click());
    let mut child = ui.new_child(egui::UiBuilder::new().id_salt("address_bar").max_rect(rect).layout(egui::Layout::left_to_right(egui::Align::Center)));
    let resp = field_frame().show(&mut child, |ui| {
        ui.set_width(width - 14.0);
        ui.set_height(h - 2.0);
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let mut target = None;
            if app.tab == Tab::Files && app.pane().ex.is_tag() {
                let dir = app.pane().ex.dir.clone();
                let ir = ui.allocate_exact_size(vec2(22.0, 16.0), Sense::hover()).0;
                tags::paint_glyph(ui.painter(), Rect::from_center_size(ir.center(), vec2(16.0, 16.0)), tags::view_color(&dir).unwrap_or(MUTED()));
                ui.add_space(6.0);
                ui.label(RichText::new("Tags").size(13.0).color(MUTED()));
                ui.add_space(8.0);
                ui.label(RichText::new(icon::CHEVRON_RIGHT).size(12.0).color(MUTED()));
                ui.add_space(8.0);
                ui.label(RichText::new(app.pane().ex.title()).size(13.0));
            } else if app.tab == Tab::Files {
                let dir = app.pane().ex.dir.clone();
                let ir = ui.allocate_exact_size(vec2(22.0, 16.0), Sense::hover()).0;
                app.icons.paint(ui.painter(), Rect::from_center_size(ir.center(), vec2(16.0, 16.0)), &dir, true, true);
                for (k, (label, path)) in crumbs(&dir).into_iter().enumerate() {
                    if k > 0 {
                        ui.add_space(4.0);
                        ui.label(RichText::new(icon::CHEVRON_RIGHT).size(12.0).color(MUTED()));
                        ui.add_space(4.0);
                    }
                    if ui.add(egui::Button::new(RichText::new(label).size(13.0)).frame(false)).clicked() {
                        target = Some(path);
                    }
                }
            } else {
                let (ic, name, section) = page_info(app.tab);
                ui.label(RichText::new(ic).size(14.0).color(ACCENT()));
                ui.add_space(8.0);
                if let Some(s) = section {
                    ui.label(RichText::new(s).size(13.0).color(MUTED()));
                    ui.add_space(8.0);
                    ui.label(RichText::new(icon::CHEVRON_RIGHT).size(12.0).color(MUTED()));
                    ui.add_space(8.0);
                }
                ui.label(RichText::new(name).size(13.0));
            }
            target
        })
        .inner
    });
    if let Some(t) = resp.inner {
        go(app, Place::Folder(t));
    } else if bar.clicked() {
        app.address_edit = Some(address_text(app));
    }
}

/// Go wherever the address bar says: a folder, a file (opened), or a page.
fn go_to_typed(app: &mut App, text: &str) {
    let t = text.trim().trim_matches('"');
    if t.is_empty() {
        return;
    }
    let expanded = expand_env(t);
    let p = btu_shell::disk_path(&expanded);
    if p.is_dir() {
        go(app, Place::Folder(expanded));
        return;
    }
    if p.is_file() {
        if let Err(e) = btu_shell::open(&expanded) {
            app.toast(e, false);
        }
        return;
    }
    let lower = t.to_lowercase();
    let all = BACKUP_PAGES.iter().chain(TOOL_PAGES.iter());
    if lower == "home" {
        go(app, Place::Page(Tab::Home));
    } else if let Some((tab, _, _)) = all.into_iter().find(|(_, _, n)| n.to_lowercase() == lower) {
        go(app, Place::Page(*tab));
    } else {
        app.toast(format!("Can't find '{t}'"), false);
    }
}

/// `%USERPROFILE%\x` as the shell would read it.
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        let after = &rest[a + 1..];
        let Some(b) = after.find('%') else { break };
        out.push_str(&rest[..a]);
        let name = &after[..b];
        match std::env::var(name) {
            Ok(v) => out.push_str(&v),
            Err(_) => {
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
        }
        rest = &after[b + 1..];
    }
    out.push_str(rest);
    out
}

/// The search box. With Everything running it searches everything under
/// the folder (or, toggled, every drive); without, it filters the folder.
fn search_box(app: &mut App, ui: &mut egui::Ui, width: f32) {
    let id = egui::Id::unique(("search", app.cur, app.tabs[app.cur].active));
    let everything = !app.pane().ex.is_tag() && super::explorer::everything_on();
    field_frame().show(ui, |ui| {
        ui.set_width(width - 14.0);
        ui.set_height(30.0);
        ui.horizontal_centered(|ui| {
            ui.label(RichText::new(icon::SEARCH).size(12.0).color(MUTED()));
            let focus = std::mem::take(&mut app.search_focus);
            let v = &mut app.pane_mut().ex;
            let r = ui.add(
                egui::TextEdit::singleline(&mut v.filter)
                    .id(id)
                    .frame(egui::Frame::NONE)
                    .desired_width(width - if everything { 86.0 } else { 60.0 }),
            );
            if everything {
                let (col, tip) = if v.everywhere {
                    (ACCENT(), "Searching every drive with Everything. Click to search only under this folder")
                } else {
                    (MUTED(), "Searching under this folder with Everything. Click to search every drive")
                };
                let b = egui::Button::new(RichText::new(icon::DRIVE).size(13.0).color(col)).frame(false).min_size(vec2(22.0, 22.0));
                if ui.add(b).on_hover_text(tip).clicked() {
                    v.everywhere = !v.everywhere;
                }
            }
            if focus {
                r.request_focus();
            }
            if r.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                v.filter.clear();
                r.surrender_focus();
            }
        });
    });
}

fn section_head(ui: &mut egui::Ui, app: &mut App, key: &'static str, title: &str, first: bool) -> bool {
    let open = !app.collapsed.contains(key);
    if !first {
        ui.add_space(10.0);
    }
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::click());
    let col = if r.hovered() { TEXT() } else { MUTED() };
    ui.painter().text(rect.left_center() + vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, title, egui::FontId::new(12.0, style::semibold()), col);
    if r.hovered() {
        ui.painter().text(
            rect.right_center() - vec2(8.0, 0.0),
            egui::Align2::RIGHT_CENTER,
            if open { icon::CHEVRON_DOWN } else { icon::CHEVRON_RIGHT },
            egui::FontId::proportional(9.0),
            MUTED(),
        );
    }
    if r.clicked() {
        if open {
            app.collapsed.insert(key.to_string());
        } else {
            app.collapsed.remove(key);
        }
    }
    open
}

pub(super) enum Glyph<'a> {
    Font(&'a str),
    Shell(&'a str),
    /// A pinned folder's icon with its drive badge ([`pin_glyph`]).
    Pin(&'a str),
    /// A font glyph in its own colour (a tag's).
    Color(&'a str, Color32),
}

/// What a sidebar row shows besides its glyph and name.
#[derive(Default)]
pub(super) struct Deco {
    /// Room for a status mark before the glyph (painted by the caller at
    /// [`Row::mark`]).
    pub mark: bool,
    /// Right-aligned text, in its colour.
    pub right: Option<(String, Color32)>,
    /// Struck through and dimmed (left out of the backups).
    pub dim: bool,
    /// Can be dragged (a pinned folder, to sort the pins).
    pub drag: bool,
}

/// What happened to a sidebar row.
pub(super) struct Row {
    pub r: egui::Response,
    /// The chevron was clicked (open or close the folder in the tree).
    pub toggled: bool,
    /// Files dropped on it.
    pub dropped: Option<Vec<String>>,
    /// Where the status mark goes, when [`Deco::mark`].
    pub mark: Rect,
    /// Where the name is drawn (to the row's right edge).
    pub text: Rect,
    /// The click landed on the name itself.
    pub on_name: bool,
}

/// A sidebar tree folder being renamed: `at` is when its name box opens
/// (a slow second click); `None` once it is open.
pub(super) struct TreeRename {
    root: String,
    path: String,
    text: String,
    at: Option<std::time::Instant>,
    started: bool,
}

/// One sidebar row, indented `depth` levels. `open` gives it a chevron;
/// `drop_on` makes it take dropped files.
#[allow(clippy::too_many_arguments)]
pub(super) fn side_row(ui: &mut egui::Ui, app: &mut App, depth: usize, open: Option<bool>, selected: bool, g: Glyph, text: &str, drop_on: Option<&str>, deco: &Deco) -> Row {
    let row_h = app.settings.explorer.side_row_height();
    let sense = if deco.drag { Sense::click_and_drag() } else { Sense::click() };
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), sense);
    let indent = depth as f32 * 14.0;
    let mut dropped = None;
    let mut drop_hover = false;
    if let Some(dir) = drop_on {
        drop_hover = r.dnd_hover_payload::<explorer::DragFiles>().is_some();
        if let Some(d) = r.dnd_release_payload::<explorer::DragFiles>()
            && !d.0.iter().any(|p| p.eq_ignore_ascii_case(dir))
        {
            dropped = Some(d.0.clone());
        }
    }
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 6, ACCENT_BG());
        p.rect_filled(Rect::from_center_size(rect.left_center() + vec2(1.5, 0.0), vec2(3.0, 14.0)), 2, ACCENT());
    } else if r.hovered() {
        p.rect_filled(rect, 6, SURFACE());
    }
    if drop_hover {
        p.rect_stroke(rect, 6, Stroke::new(1.5, ACCENT()), egui::StrokeKind::Inside);
    }
    let mut toggled = false;
    if let Some(o) = open {
        let chev = Rect::from_center_size(rect.left_center() + vec2(12.0 + indent, 0.0), vec2(18.0, row_h.min(24.0)));
        let cr = ui.interact(chev, r.id.with("chevron"), Sense::click());
        let col = if cr.hovered() { TEXT() } else { MUTED().gamma_multiply(0.8) };
        ui.painter().text(chev.center(), egui::Align2::CENTER_CENTER, if o { icon::CHEVRON_DOWN } else { icon::CHEVRON_RIGHT }, egui::FontId::proportional(9.0), col);
        toggled = cr.clicked();
    }
    let lead = if deco.mark { 16.0 } else { 0.0 };
    let mark = Rect::from_center_size(rect.left_center() + vec2(28.0 + indent, 0.0), vec2(14.0, 14.0));
    let ir = Rect::from_center_size(rect.left_center() + vec2(32.0 + indent + lead, 0.0), vec2(16.0, 16.0));
    match g {
        Glyph::Font(ic) => {
            ui.painter().text(ir.center(), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(14.0), if selected { ACCENT() } else { MUTED() });
        }
        Glyph::Shell(path) => app.icons.paint(ui.painter(), ir, path, true, true),
        Glyph::Color(ic, c) => {
            ui.painter().text(ir.center(), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(14.0), c);
        }
        Glyph::Pin(path) => {
            let bg = if selected {
                ACCENT_BG()
            } else if r.hovered() {
                SURFACE()
            } else {
                NAV()
            };
            pin_glyph(app, ui.painter(), ir, path, bg);
        }
    }
    let mut right_edge = rect.right() - 6.0;
    if let Some((t, c)) = &deco.right {
        let g = ui.painter().layout_no_wrap(t.clone(), egui::FontId::proportional(11.0), *c);
        right_edge -= g.size().x + 8.0;
        ui.painter().galley(egui::pos2(rect.right() - 6.0 - g.size().x, rect.center().y - g.size().y / 2.0), g, *c);
    }
    let tr = Rect::from_min_max(rect.left_top() + vec2(48.0 + indent + lead, 0.0), egui::pos2(right_edge, rect.bottom()));
    let col = if selected {
        style::ON_TINT()
    } else if deco.dim {
        MUTED().gamma_multiply(0.7)
    } else {
        TEXT()
    };
    let gal = ui.painter().layout_no_wrap(text.to_string(), egui::FontId::proportional(13.0), col);
    let at = egui::pos2(tr.left(), rect.center().y - gal.size().y / 2.0);
    let clip = ui.painter().with_clip_rect(tr);
    if deco.dim {
        clip.hline(at.x..=at.x + gal.size().x.min(tr.width()), rect.center().y, Stroke::new(1.0, col));
    }
    let name_w = gal.size().x.min(tr.width());
    let on_name = r.clicked() && r.interact_pointer_pos().is_some_and(|p| p.x >= tr.left() - 2.0 && p.x <= tr.left() + name_w + 4.0);
    clip.galley(at, gal, col);
    Row { r, toggled, dropped, mark, text: tr, on_name }
}

/// `pin`: offer Unpin (`Some(true)`, it is pinned) or Pin to sidebar
/// (`Some(false)`). `deletable`: offer Delete (not for a drive or a pinned
/// folder itself). `tree`: the sidebar root it shows under, to offer Expand
/// and Collapse all.
fn folder_menu(r: &egui::Response, path: &str, pin: Option<bool>, deletable: bool, tree: Option<&str>) -> Option<explorer::Act> {
    if explorer::shift_right_click(r) {
        return Some(explorer::Act::ShellMenu(vec![path.to_string()]));
    }
    let mut acts = Vec::new();
    r.context_menu(|ui| {
        ui.set_min_width(190.0);
        let p = || path.to_string();
        explorer::menu_item(ui, &mut acts, icon::ADD, "Open in new tab", explorer::Act::NewTab(p()));
        explorer::menu_item(ui, &mut acts, icon::NEW_WINDOW, "Open in new window", explorer::Act::NewWindow(p()));
        explorer::menu_item(ui, &mut acts, icon::SPLIT, "Open in other pane", explorer::Act::OtherPane(p()));
        match pin {
            Some(true) => explorer::menu_item(ui, &mut acts, icon::UNPIN, "Unpin from sidebar", explorer::Act::Unpin(p())),
            Some(false) => explorer::menu_item(ui, &mut acts, icon::PIN, "Pin to sidebar", explorer::Act::Pin(p())),
            None => {}
        }
        explorer::menu_item(ui, &mut acts, icon::TERMINAL, "Open in Terminal", explorer::Act::Terminal(p()));
        ui.separator();
        tags::menu(ui, &[p()], &mut acts);
        if let Some(root) = tree {
            ui.separator();
            explorer::menu_item(ui, &mut acts, icon::CHEVRON_DOWN, "Expand all", explorer::Act::ExpandAll(root.to_string(), p()));
            explorer::menu_item(ui, &mut acts, icon::CHEVRON_RIGHT, "Collapse all", explorer::Act::CollapseAll(root.to_string(), p()));
        }
        if deletable {
            ui.separator();
            explorer::delete_item(ui, &mut acts, vec![p()]);
            ui.separator();
        }
        explorer::menu_item(ui, &mut acts, icon::INFO, "Properties", explorer::Act::Properties(p()));
        ui.separator();
        explorer::menu_item(ui, &mut acts, icon::MORE, "More options", explorer::Act::ShellMenu(vec![p()]));
    });
    acts.pop()
}

/// A folder tree in the sidebar: which [`tree::Tree`] it is, and what its
/// rows add and do. [`folder_tree`] draws it.
pub(super) trait Folders {
    fn tree<'a>(&self, app: &'a mut App) -> &'a mut tree::Tree;
    /// The root being drawn, when each keeps its own open folders (see
    /// [`tree::Tree::is_open`]).
    fn root(&self) -> &str {
        ""
    }
    /// The folder shown, highlighted.
    fn selected(&self, app: &App, path: &str) -> bool;
    /// The folder shown, if it is in this tree (its row is drawn even out
    /// of view while the tree waits to scroll to it).
    fn shown(&self, app: &App) -> Option<String>;
    /// Before the row is drawn: what it shows besides its name.
    fn deco(&mut self, app: &mut App, ui: &egui::Ui, depth: usize, name: &str, path: &str) -> Deco;
    /// The row's icon: the shell's for the folder, unless the tree has its
    /// own for it.
    fn glyph<'p>(&self, _depth: usize, path: &'p str) -> Glyph<'p> {
        Glyph::Shell(path)
    }
    /// Takes dropped files.
    fn drop(&self) -> bool {
        false
    }
    /// Its folders below the roots are renamed by a slow second click.
    fn renames(&self) -> bool {
        false
    }
    /// After it is drawn (and opened or closed): open the folder, menus,
    /// marks.
    fn row(&mut self, app: &mut App, ui: &mut egui::Ui, depth: usize, path: &str, sel: bool, row: Row);
}

/// Room for `n` sidebar rows `step` apart, drawn as nothing.
fn skip_rows(ui: &mut egui::Ui, n: usize, step: f32) {
    if n > 0 {
        // The gap after the last row is added by the layout.
        let gap = ui.spacing().item_spacing.y;
        ui.allocate_space(vec2(ui.available_width(), n as f32 * step - gap));
        // Each row takes one id: the rows drawn keep theirs however far the
        // tree is scrolled (a click or an open menu stays on its row).
        ui.skip_ahead_auto_ids(n - 1);
    }
}

/// A folder of a sidebar tree, with its subfolders below it when opened.
/// A click on the row opens the folder and expands it; on the folder
/// already shown it folds and unfolds it. With double click set, a click
/// only opens the folder and a double click folds and unfolds it.
///
/// Only the rows in view are drawn; the others just take their room (a
/// drive opened all the way down can have tens of thousands).
pub(super) fn folder_tree(ui: &mut egui::Ui, app: &mut App, ctx: &egui::Context, f: &mut impl Folders, depth: usize, name: &str, path: &str) {
    let root = f.root().to_string();
    let step = app.settings.explorer.side_row_height() + ui.spacing().item_spacing.y;
    let rows = f.tree(app).rows(&root, path);
    // The folder shown, under this one, still to be scrolled to.
    let find = if f.tree(app).wants_scroll() { f.shown(app).filter(|s| btu_jobs::selection::within(s, path)) } else { None };
    let (top, clip) = (ui.cursor().top(), ui.clip_rect());
    if find.is_none() && (top >= clip.bottom() || top + rows as f32 * step <= clip.top()) {
        skip_rows(ui, rows, step);
        return;
    }
    let open = f.tree(app).is_open(&root, path);
    let sel = f.selected(app, path);
    // A folder known to have no subfolders gets no arrow.
    let arrow = (!f.tree(app).known_empty(path)).then_some(open);
    let deco = f.deco(app, ui, depth, name, path);
    let row = side_row(ui, app, depth, arrow, sel, f.glyph(depth, path), name, f.drop().then_some(path), &deco);
    // Only when the row is out of view: a row already on screen stays put,
    // so a click never moves the tree under the pointer.
    if sel && f.tree(app).take_scroll() && !ui.clip_rect().contains_rect(row.r.rect) {
        row.r.scroll_to_me(Some(egui::Align::Center));
    }
    // A click on the name of the folder already picked renames it (after
    // a pause) instead of opening or closing it.
    let renaming = f.renames() && depth > 0 && sel && row.on_name && app.settings.explorer.rename_click;
    let expand = if app.settings.explorer.tree_double_click {
        row.r.double_clicked()
    } else {
        row.r.clicked() && (sel || !open) && !renaming
    };
    if row.toggled || (expand && arrow.is_some()) {
        f.tree(app).toggle(&root, path, ctx);
        ctx.request_repaint();
    }
    f.row(app, ui, depth, path, sel, row);
    if !open || !f.tree(app).is_open(&root, path) {
        return;
    }
    // Subfolders still being read show nothing (no placeholder row to jump
    // in and out); they appear when they are in. Of those in, only the ones
    // whose rows reach into view are drawn (and the one holding the folder
    // to scroll to).
    let base = ui.cursor().top();
    let Some((todo, all)) = f.tree(app).children(&root, path, ctx).map(|(kids, starts)| {
        let n = kids.len();
        let y = |row: usize| base + row as f32 * step;
        // Subfolder `i` takes rows `starts[i]..starts[i + 1]`.
        let from = starts[1..].partition_point(|&end| y(end) <= clip.top());
        let to = starts[..n].partition_point(|&start| y(start) < clip.bottom());
        let mut pick: Vec<usize> = (from..to.max(from)).collect();
        if let Some(s) = &find
            && let Some(i) = kids.iter().position(|(_, p)| btu_jobs::selection::within(s, p))
            && !pick.contains(&i)
        {
            pick.push(i);
            pick.sort_unstable();
        }
        let todo: Vec<(usize, usize, String, String)> = pick.into_iter().map(|i| (starts[i], starts[i + 1], kids[i].0.clone(), kids[i].1.clone())).collect();
        (todo, starts[n])
    }) else {
        return;
    };
    let mut done = 0;
    for (start, end, n, p) in todo {
        skip_rows(ui, start - done, step);
        folder_tree(ui, app, ctx, f, depth + 1, &n, &p);
        done = end;
    }
    skip_rows(ui, all - done, step);
}

/// The sidebar's own tree: pinned folders and drives, opened in the
/// explorer.
struct Places<'a> {
    here: &'a Place,
    acts: &'a mut Vec<explorer::Act>,
    /// The root being drawn: pinned (can be unpinned), its tip, and how full
    /// its drive is.
    pinned: bool,
    hover: String,
    usage: Option<f32>,
    /// The root's own path.
    root: String,
    /// A pinned root's row is being dragged, or was just let go of.
    dragging: bool,
    dropped: bool,
}

/// A folder path to compare: any case, with or without a trailing `\`.
fn same_dir(a: &str, b: &str) -> bool {
    a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'))
}

impl Folders for Places<'_> {
    fn tree<'a>(&self, app: &'a mut App) -> &'a mut tree::Tree {
        &mut app.tree
    }

    fn root(&self) -> &str {
        &self.root
    }

    /// Only under the root the pane is browsed under, not in another copy.
    fn selected(&self, app: &App, path: &str) -> bool {
        matches!(self.here, Place::Folder(d) if same_dir(d, path)) && same_dir(&app.pane().tree_root, &self.root)
    }

    fn shown(&self, app: &App) -> Option<String> {
        match self.here {
            Place::Folder(d) if same_dir(&app.pane().tree_root, &self.root) => Some(d.clone()),
            _ => None,
        }
    }

    /// A pin is dragged to sort the pins.
    fn deco(&mut self, _: &mut App, _: &egui::Ui, depth: usize, _: &str, _: &str) -> Deco {
        Deco { drag: depth == 0 && self.pinned, ..Deco::default() }
    }

    fn drop(&self) -> bool {
        true
    }

    fn renames(&self) -> bool {
        true
    }

    /// A pin shows its drive letter on its icon.
    fn glyph<'p>(&self, depth: usize, path: &'p str) -> Glyph<'p> {
        if depth == 0 && self.pinned { Glyph::Pin(path) } else { Glyph::Shell(path) }
    }

    fn row(&mut self, app: &mut App, ui: &mut egui::Ui, depth: usize, path: &str, sel: bool, row: Row) {
        let root = depth == 0;
        if !root {
            self.rename(app, ui, path, sel, &row);
        }
        if root && self.pinned {
            self.dragging = row.r.dragged();
            self.dropped = row.r.drag_stopped();
        }
        if root && let Some(used) = self.usage {
            let rr = row.r.rect;
            let full = Rect::from_min_size(rr.left_bottom() + vec2(48.0, -5.0), vec2(rr.width() - 60.0, 2.0));
            ui.painter().rect_filled(full, 1, BORDER());
            let bar = Rect::from_min_size(full.min, vec2(full.width() * used, 2.0));
            ui.painter().rect_filled(bar, 1, if used > 0.9 { style::RED() } else { ACCENT().gamma_multiply(0.8) });
        }
        // Del now works on this folder (see `App::tree_del`).
        if row.r.clicked() || row.r.secondary_clicked() {
            app.tree_del = (!root).then(|| path.to_string());
        }
        if !row.toggled && row.r.clicked() && !sel {
            // Picked in the tree: browse on under this root (not jump to
            // the same folder under another, e.g. Downloads under Pinned).
            // Its row is where the user is looking: no scrolling to it.
            if !matches!(self.here, Place::Folder(d) if same_dir(d, path)) {
                go(app, Place::Folder(path.to_string()));
            }
            app.pane_mut().tree_root = self.root.clone();
            app.tree_at = tree_at(path, &self.root);
        }
        if row.r.middle_clicked() {
            app.tree_pick = Some(self.root.clone());
            self.acts.push(explorer::Act::NewTab(path.to_string()));
        }
        if let Some(d) = row.dropped {
            self.acts.push(explorer::Act::DropInto(d, path.to_string()));
        }
        let r = row.r.on_hover_text(if root { self.hover.as_str() } else { path });
        // Any folder but a drive itself can be pinned; a pin is unpinned
        // from its own row (its copy under its drive offers neither).
        let pin = if app.settings.pins.iter().any(|p| same_dir(p, path)) {
            (root && self.pinned).then_some(true)
        } else {
            (!root).then_some(false)
        };
        if let Some(a) = folder_menu(&r, path, pin, !root, Some(&self.root)) {
            if matches!(a, explorer::Act::NewTab(_) | explorer::Act::OtherPane(_)) {
                app.tree_pick = Some(self.root.clone());
            }
            self.acts.push(a);
        }
    }
}

impl Places<'_> {
    /// Renaming a folder in the tree: a slow second click on the name of
    /// the folder shown starts it; its box opens over the name.
    fn rename(&mut self, app: &mut App, ui: &mut egui::Ui, path: &str, sel: bool, row: &Row) {
        let mine = |t: &TreeRename| t.path == path && t.root == self.root;
        let m = ui.input(|i| i.modifiers);
        if row.r.clicked() {
            let again = sel && row.on_name && m.is_none() && app.settings.explorer.rename_click && !row.r.double_clicked() && !row.r.triple_clicked();
            if again {
                let delay = std::time::Duration::from_millis(app.settings.explorer.rename_delay.into());
                let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                app.tree_rename = Some(TreeRename { root: self.root.clone(), path: path.to_string(), text: name, at: Some(std::time::Instant::now() + delay), started: false });
            } else if app.tree_rename.as_ref().is_some_and(|t| t.at.is_some()) {
                app.tree_rename = None;
            }
        }
        if (row.r.double_clicked() || row.r.secondary_clicked() || row.r.drag_started()) && app.tree_rename.as_ref().is_some_and(|t| mine(t) && t.at.is_some()) {
            app.tree_rename = None;
        }
        let Some(t) = app.tree_rename.as_mut().filter(|t| mine(t)) else { return };
        if let Some(at) = t.at {
            let now = std::time::Instant::now();
            if !sel {
                app.tree_rename = None;
            } else if now < at {
                ui.ctx().request_repaint_after(at - now);
            } else {
                t.at = None;
                ui.ctx().request_repaint();
            }
            return;
        }
        let id = egui::Id::unique(("tree_rename", &self.root, path));
        let at = Rect::from_min_max(row.text.left_top() - vec2(4.0, 0.0), row.text.right_bottom()).shrink2(vec2(0.0, 2.0));
        let resp = ui.put(at, egui::TextEdit::singleline(&mut t.text).id(id).margin(vec2(4.0, 1.0)));
        if !t.started {
            t.started = true;
            resp.request_focus();
            if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
                let n = t.text.chars().count();
                st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(n))));
                st.store(ui.ctx(), id);
            }
        } else if ui.input(|i| i.key_pressed(Key::Escape)) {
            app.tree_rename = None;
        } else if resp.lost_focus() {
            let text = t.text.trim().to_string();
            let old = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            app.tree_rename = None;
            // The Enter that ended it mustn't also open what the list has selected.
            ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter));
            if !text.is_empty() && text != old {
                self.acts.push(explorer::Act::Rename(path.to_string(), text));
            }
        }
    }
}

/// What the tree was last opened down to: the folder and its root.
fn tree_at(dir: &str, root: &str) -> String {
    format!("{}|{}", dir.trim_end_matches('\\'), root).to_lowercase()
}

/// When the folder shown changes, open the sidebar tree down to it and
/// scroll its row into view, as Explorer's navigation pane does.
fn reveal(app: &mut App, here: &Place, ctx: &egui::Context) {
    let Place::Folder(dir) = here else {
        app.tree_at.clear();
        return;
    };
    if tags::is_view(dir) {
        app.tree_at.clear();
        return;
    }
    let roots: Vec<String> = app
        .settings
        .pins
        .iter()
        .cloned()
        .chain(app.drives.iter().filter(|d| d.total.is_some()).map(|d| d.root.clone()))
        .collect();
    // Folders saved open before each root kept its own, once the drives
    // are known (else those under a drive would be lost).
    if !app.drives.is_empty() {
        app.tree.adopt(&roots);
    }
    // Moved to another folder, or to the other pane (its own root).
    let prefer = app.pane().tree_root.clone();
    if tree_at(dir, &prefer) == app.tree_at {
        return;
    }
    let root = app.tree.reveal(dir, &prefer, &roots, true, ctx).unwrap_or(prefer);
    app.tree_at = tree_at(dir, &root);
    app.pane_mut().tree_root = root;
}

/// One section of the sidebar, under its heading.
fn sidebar_section(ui: &mut egui::Ui, app: &mut App, ctx: &egui::Context, sec: SideSection, here: &Place, acts: &mut Vec<explorer::Act>) {
    match sec {
        SideSection::Home => {}
        SideSection::Pinned => {
            // Each pin's top (its row, then its open folders), the pin being
            // dragged and whether it was let go of.
            let pins = app.settings.pins.clone();
            let mut tops = Vec::with_capacity(pins.len() + 1);
            let mut drag = None;
            for (i, path) in pins.iter().enumerate() {
                tops.push(ui.cursor().top());
                let mut f = Places { here, acts: &mut *acts, pinned: true, hover: path.clone(), usage: None, root: path.clone(), dragging: false, dropped: false };
                folder_tree(ui, app, ctx, &mut f, 0, &folder_title(path), path);
                if f.dragging || f.dropped {
                    drag = Some((i, f.dropped));
                }
            }
            tops.push(ui.cursor().top());
            if let Some((from, dropped)) = drag
                && let Some(y) = ui.input(|i| i.pointer.latest_pos()).map(|p| p.y)
            {
                let half = app.settings.explorer.side_row_height() / 2.0;
                // Where it goes in, counted before it is taken out: past
                // every pin whose own row's middle is above the pointer.
                let at = tops[..pins.len()].iter().filter(|&&t| t + half < y).count();
                let to = if at > from { at - 1 } else { at };
                if dropped {
                    if to != from {
                        let p = app.settings.pins.remove(from);
                        app.settings.pins.insert(to, p);
                        app.save_settings();
                    }
                } else {
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                    if to != from {
                        let r = ui.max_rect();
                        let ly = tops[at] - ui.spacing().item_spacing.y / 2.0;
                        ui.painter().hline(r.left()..=r.right(), ly, Stroke::new(2.0, ACCENT()));
                    }
                }
            }
        }
        SideSection::Drives => {
            let ds = app.drives.clone();
            for d in ds.iter().filter(|d| d.total.is_some()) {
                let (hover, usage) = match (d.free, d.total) {
                    (Some(f), Some(t)) if t > 0 => (format!("{} free of {}", human_bytes(f), human_bytes(t)), Some(1.0 - f as f32 / t as f32)),
                    _ => (String::new(), None),
                };
                let mut f = Places { here, acts: &mut *acts, pinned: false, hover, usage, root: d.root.clone(), dragging: false, dropped: false };
                folder_tree(ui, app, ctx, &mut f, 0, &folder_title(&d.root), &d.root);
            }
        }
        SideSection::Tags => {
            let dir = match here {
                Place::Folder(d) => Some(d.as_str()),
                Place::Page(_) => None,
            };
            tags::sidebar(ui, app, dir, acts);
        }
        SideSection::Backup | SideSection::Tools => {
            let pages = if sec == SideSection::Backup { &BACKUP_PAGES[..] } else { &TOOL_PAGES[..] };
            let here = here.clone();
            for (t, ic, name) in pages {
                // The Backup commander's folder tree opens under it.
                let tree = *t == Tab::Commander && !app.recovery;
                let open = tree.then_some(app.commander.rail_open);
                let row = side_row(ui, app, 0, open, here == Place::Page(*t), Glyph::Font(ic), name, None, &Deco::default());
                if row.toggled {
                    app.commander.rail_open = !app.commander.rail_open;
                } else if row.r.clicked() {
                    go(app, Place::Page(*t));
                }
                if row.r.middle_clicked() {
                    new(app, Place::Page(*t), true);
                }
                if tree && app.commander.rail_open {
                    let page_open = here == Place::Page(Tab::Commander);
                    if commander::rail(app, ui, ctx, page_open) && !page_open {
                        go(app, Place::Page(Tab::Commander));
                    }
                }
            }
        }
    }
}

/// The sidebar: Home, pinned folders, drives (each a folder tree), tags,
/// the backup pages and tools, in the order and as many as Settings says,
/// and Settings at the bottom.
pub fn sidebar(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let w = if app.sidebar_w > 0.0 { app.sidebar_w } else { Layout::SIDEBAR_W };
    let shown = egui::Panel::left(("sidebar", app.layout_gen))
        .resizable(true)
        .default_size(w)
        .size_range(180.0..=420.0)
        .frame(egui::Frame::new().fill(NAV()).inner_margin(egui::Margin { left: 8, right: 8, top: 4, bottom: 10 }))
        .show(ui, |ui| {
            let here = current(app);
            reveal(app, &here, ctx);
            let mut acts: Vec<explorer::Act> = Vec::new();
            // Room for what sits under the tree, as tall as it was last frame.
            let bottom_id = egui::Id::unique("sidebar_bottom");
            let bottom = ui.data(|d| d.get_temp::<f32>(bottom_id)).unwrap_or(48.0);
            egui::ScrollArea::vertical()
                .max_height(ui.available_height() - bottom)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    // The sections in the order Settings has them; the
                    // first one shown gets no gap above it.
                    let mut first = true;
                    for item in app.settings.sidebar_items().into_iter().filter(|i| i.shown) {
                        let sec = item.section;
                        if sec == SideSection::Home {
                            if !first {
                                ui.add_space(10.0);
                            }
                            first = false;
                            if side_row(ui, app, 0, None, here == Place::Page(Tab::Home), Glyph::Font(icon::HOME), "Home", None, &Deco::default()).r.clicked() {
                                go(app, Place::Page(Tab::Home));
                            }
                            continue;
                        }
                        // Tags are not kept in the recovery window.
                        if sec == SideSection::Tags && app.recovery {
                            continue;
                        }
                        let open = section_head(ui, app, sec.key(), sec.title(), first);
                        first = false;
                        if open {
                            sidebar_section(ui, app, ctx, sec, &here, &mut acts);
                        }
                    }
                });
            ui.add_space((ui.available_height() - bottom).max(0.0));
            let top = ui.cursor().top();
            ui.separator();
            if side_row(ui, app, 0, None, here == Place::Page(Tab::Settings), Glyph::Font(icon::SETTINGS), "Settings", None, &Deco::default()).r.clicked() {
                go(app, Place::Page(Tab::Settings));
            }
            let used = ui.cursor().top() - top;
            if (used - bottom).abs() > 0.5 {
                ui.data_mut(|d| d.insert_temp(bottom_id, used));
                ctx.request_repaint();
            }
            for a in acts {
                match explorer::apply(app, ctx, a) {
                    Ok(Some(m)) => app.toast(m, true),
                    Ok(None) => {}
                    Err(e) => app.toast(e, false),
                }
            }
        });
    app.sidebar_w = shown.response.rect.width();
    // A click anywhere else takes the keyboard (Del) away from the tree.
    let side = shown.response.rect;
    if ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !side.contains(p))) {
        app.tree_del = None;
    }
}

fn card_click(ui: &mut egui::Ui, size: egui::Vec2, add: impl FnOnce(&mut egui::Ui, Rect)) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    ui.painter().rect(rect, 8, if r.hovered() { HOVER() } else { style::SURFACE() }, Stroke::new(1.0, BORDER()), egui::StrokeKind::Inside);
    add(ui, rect);
    r
}

/// A Home section's heading, with an arrow to fold it away (kept with the
/// sidebar's folded sections). True while it is open.
fn home_head(ui: &mut egui::Ui, app: &mut App, key: &str, title: &str) -> bool {
    let open = !app.collapsed.contains(key);
    let r = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let chev = if open { icon::CHEVRON_DOWN } else { icon::CHEVRON_RIGHT };
            let a = ui.add(egui::Label::new(RichText::new(chev).size(11.0).color(MUTED())).sense(Sense::click()));
            let b = ui.add(egui::Label::new(RichText::new(title).size(15.0).family(style::semibold())).sense(Sense::click()));
            a.union(b)
        })
        .inner;
    let r = r.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(if open { "Fold away" } else { "Show" });
    if r.clicked() {
        if open {
            app.collapsed.insert(key.to_string());
        } else {
            app.collapsed.remove(key);
        }
    }
    if open {
        ui.add_space(6.0);
    }
    open
}

/// The Home page: pinned folders, drives and how the backups are doing
/// above, the history filling the rest.
pub fn home(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let mut acts = Vec::new();
    let top = (ui.available_height() * 0.45).max(120.0);
    egui::ScrollArea::vertical().id_salt("home_top").max_height(top).auto_shrink([false, true]).show(ui, |ui| {
        ui.add_space(6.0);
        let quick = home_head(ui, app, "home_quick", "Quick access");
        let folders: Vec<(String, String)> = if quick { app.settings.pins.iter().map(|p| (folder_title(p), p.clone())).collect() } else { Vec::new() };
        if quick && folders.is_empty() {
            ui.label(RichText::new("Nothing pinned. Right-click a folder and pick Pin to sidebar.").color(MUTED()));
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 10.0);
            for (name, path) in &folders {
                let r = card_click(ui, vec2(210.0, 62.0), |ui, rect| {
                    let ir = Rect::from_center_size(rect.left_center() + vec2(26.0, 0.0), vec2(24.0, 24.0));
                    let hovered = ui.rect_contains_pointer(rect);
                    pin_glyph(app, ui.painter(), ir, path, if hovered { HOVER() } else { SURFACE() });
                    ui.painter().text(rect.left_center() + vec2(50.0, -8.0), egui::Align2::LEFT_CENTER, name, egui::FontId::new(13.0, style::semibold()), TEXT());
                    let short = if path.chars().count() > 26 { format!("...{}", path.chars().rev().take(23).collect::<Vec<_>>().into_iter().rev().collect::<String>()) } else { path.clone() };
                    ui.painter().text(rect.left_center() + vec2(50.0, 10.0), egui::Align2::LEFT_CENTER, short, egui::FontId::proportional(11.0), MUTED());
                });
                if r.clicked() {
                    acts.push(explorer::Act::Open(vec![path.clone()]));
                }
                if r.middle_clicked() {
                    acts.push(explorer::Act::NewTab(path.clone()));
                }
                let r = r.on_hover_text(path);
                if let Some(a) = folder_menu(&r, path, Some(true), false, None) {
                    acts.push(a);
                }
            }
        });
        ui.add_space(if quick { 14.0 } else { 4.0 });
        if !home_head(ui, app, "home_drives", "Drives and backups") {
            return;
        }
        let ds: Vec<drives::Drive> = app.drives.clone();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 10.0);
            for d in ds.iter().filter(|d| d.total.is_some()) {
                let r = card_click(ui, vec2(270.0, 78.0), |ui, rect| {
                    let ir = Rect::from_center_size(rect.left_top() + vec2(26.0, 26.0), vec2(20.0, 20.0));
                    app.icons.paint(ui.painter(), ir, &d.root, true, true);
                    ui.painter().text(rect.left_top() + vec2(50.0, 18.0), egui::Align2::LEFT_CENTER, folder_title(&d.root), egui::FontId::new(13.0, style::semibold()), TEXT());
                    if let (Some(f), Some(t)) = (d.free, d.total) {
                        let used = if t > 0 { 1.0 - f as f32 / t as f32 } else { 0.0 };
                        let bar = Rect::from_min_size(rect.left_top() + vec2(50.0, 34.0), vec2(rect.width() - 66.0, 6.0));
                        ui.painter().rect_filled(bar, 3, BORDER());
                        ui.painter().rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * used, 6.0)), 3, if used > 0.9 { style::RED() } else { ACCENT() });
                        ui.painter().text(rect.left_top() + vec2(50.0, 56.0), egui::Align2::LEFT_CENTER, format!("{} free of {}", human_bytes(f), human_bytes(t)), egui::FontId::proportional(11.0), MUTED());
                    }
                });
                if r.clicked() {
                    acts.push(explorer::Act::Open(vec![d.root.clone()]));
                }
                if r.middle_clicked() {
                    acts.push(explorer::Act::NewTab(d.root.clone()));
                }
            }
            let now = now_secs();
            let jobs: Vec<_> = app.cfg.jobs.iter().filter(|j| j.enabled).collect();
            let r = card_click(ui, vec2(270.0, 78.0), |ui, rect| {
                let healths: Vec<_> = jobs.iter().map(|j| job_health(j, &app.state, now)).collect();
                let red = healths.iter().filter(|h| h.0 == style::RED()).count();
                let amber = healths.iter().filter(|h| h.0 == style::AMBER()).count();
                let (c, ic, text) = if jobs.is_empty() {
                    (MUTED(), icon::INFO, "No backups set up yet".to_string())
                } else if red > 0 {
                    (style::RED(), icon::ERROR, format!("{red} of {} backups failed", jobs.len()))
                } else if amber > 0 {
                    (style::AMBER(), icon::WARNING, format!("{amber} of {} backups need a look", jobs.len()))
                } else {
                    (style::GREEN(), icon::DONE, format!("All {} backups OK", jobs.len()))
                };
                ui.painter().text(rect.left_center() + vec2(26.0, 0.0), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(22.0), c);
                ui.painter().text(rect.left_center() + vec2(52.0, -9.0), egui::Align2::LEFT_CENTER, text, egui::FontId::new(14.0, style::semibold()), TEXT());
                let newest = app.state.last_ok.values().map(|r| r.finished).max();
                let sub = match newest {
                    Some(t) => format!("Last backup {}", btu_core::time::ago(t, now)),
                    None => "Open Backups to set one up".into(),
                };
                ui.painter().text(rect.left_center() + vec2(52.0, 11.0), egui::Align2::LEFT_CENTER, sub, egui::FontId::proportional(11.5), MUTED());
            });
            if r.clicked() {
                go(app, Place::Page(Tab::Dashboard));
            }
        });
        ui.add_space(6.0);
    });
    ui.add_space(8.0);
    super::history_view::show(app, ui, ctx);
    for a in acts {
        match explorer::apply(app, ctx, a) {
            Ok(Some(m)) => app.toast(m, true),
            Ok(None) => {}
            Err(e) => app.toast(e, false),
        }
    }
}

/// Where the standard folders (Desktop, Downloads...) are, in order: the
/// pins a first run starts with.
pub fn standard_folders() -> Vec<String> {
    btu_shell::com_init();
    Known::PINNED.iter().filter_map(|k| k.path().filter(|p| Path::new(p).is_dir())).collect()
}

/// A pinned folder's icon: Windows' own for it, with its drive letter on
/// a small badge over the bottom right corner, in the drive's colour (set
/// on the Settings page). `bg` is what it is drawn on (it rings the badge).
pub(super) fn pin_glyph(app: &mut App, p: &egui::Painter, rect: Rect, path: &str, bg: Color32) {
    app.icons.paint(p, rect, path, true, true);
    let letter = path.chars().next().filter(|l| l.is_ascii_alphabetic() && path[1..].starts_with(':'));
    let Some(l) = letter else { return };
    let [r, g, b] = app.settings.drive_color(l);
    drive_badge(p, rect, l, Color32::from_rgb(r, g, b), bg);
}

/// Drive letter `l` on a badge of colour `c` over `rect`'s bottom right
/// corner, cut out of what is under it by a ring of `bg`.
pub(super) fn drive_badge(p: &egui::Painter, rect: Rect, l: char, c: Color32, bg: Color32) {
    let s = rect.height();
    let font = egui::FontId::new((s * 0.5).max(8.0), style::semibold());
    // Dark text on light colours, white on the rest.
    let lum = 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
    let ink = if lum > 160.0 { Color32::from_rgb(20, 20, 20) } else { Color32::WHITE };
    let gal = p.layout_no_wrap(l.to_ascii_uppercase().to_string(), font, ink);
    let size = vec2(gal.size().x + s * 0.2, gal.size().y.min(s * 0.6)).max(vec2(s * 0.55, 0.0));
    let badge = Rect::from_min_size(rect.right_bottom() + vec2(s * 0.3, s * 0.15) - size, size);
    p.rect_filled(badge.expand(1.0), 3, bg);
    p.rect_filled(badge, 3, c);
    p.galley(badge.center() - gal.size() / 2.0, gal, ink);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn breadcrumbs_from_the_drive_down() {
        let c = crumbs("C:\\Users\\me");
        let paths: Vec<_> = c.iter().map(|x| x.1.as_str()).collect();
        assert_eq!(paths, ["C:\\", "C:\\Users", "C:\\Users\\me"]);
        assert_eq!(c[2].0, "me");
    }

    /// A folder tree that notes which rows it drew, and where.
    struct Probe {
        root: String,
        shown: Option<String>,
        drawn: Vec<(String, f32)>,
        /// Each row's id the first time it was drawn.
        ids: std::collections::HashMap<String, egui::Id>,
    }

    impl Folders for Probe {
        fn tree<'a>(&self, app: &'a mut App) -> &'a mut tree::Tree {
            &mut app.tree
        }
        fn root(&self) -> &str {
            &self.root
        }
        fn selected(&self, _: &App, path: &str) -> bool {
            self.shown.as_deref() == Some(path)
        }
        fn shown(&self, _: &App) -> Option<String> {
            self.shown.clone()
        }
        fn deco(&mut self, _: &mut App, _: &egui::Ui, _: usize, _: &str, _: &str) -> Deco {
            Deco::default()
        }
        fn row(&mut self, _: &mut App, _: &mut egui::Ui, _: usize, path: &str, _: bool, row: Row) {
            self.drawn.push((path.to_string(), row.r.rect.top()));
            // The same however far the tree is scrolled.
            let id = *self.ids.entry(path.to_string()).or_insert(row.r.id);
            assert_eq!(id, row.r.id, "{path} changed its id");
        }
    }

    /// Draw the tree `frames` times scrolled down by `offset` in a
    /// 300-point-high view: the rows drawn in the last frame (as indexes
    /// into `all`, checking each sits where its index puts it), and how tall
    /// the whole tree is.
    fn draw_tree(app: &mut App, ctx: &egui::Context, probe: &mut Probe, offset: f32, frames: usize, all: &[String]) -> (Vec<usize>, f32) {
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 600.0))),
            ..Default::default()
        };
        let step = app.settings.explorer.side_row_height() + 1.0;
        let (mut top, mut height) = (0.0, 0.0);
        for _ in 0..frames {
            probe.drawn.clear();
            let root = probe.root.clone();
            let mut out = ctx.run_ui(input(), |ui| {
                let out = egui::ScrollArea::vertical().max_height(300.0).vertical_scroll_offset(offset).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    top = ui.cursor().top();
                    folder_tree(ui, app, &ui.ctx().clone(), probe, 0, "root", &root);
                });
                height = out.content_size.y;
            });
            // No renderer takes the fonts' texture here.
            out.textures_delta.clear();
        }
        let rows = probe
            .drawn
            .iter()
            .map(|(p, y)| {
                let i = all.iter().position(|a| a == p).unwrap_or_else(|| panic!("{p} drawn but not in the tree"));
                assert!((y - (top + i as f32 * step)).abs() < 0.5, "{p} drawn at {y}, not row {i}");
                i
            })
            .collect();
        (rows, height)
    }

    #[test]
    fn only_the_rows_in_view_are_drawn_where_they_belong() {
        let base = std::env::temp_dir().join(format!("btu-sidetree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let d = base.join("tree");
        for a in 0..40 {
            for b in 0..5 {
                std::fs::create_dir_all(d.join(format!("a{a}")).join(format!("b{b}"))).unwrap();
            }
        }
        let root = d.to_string_lossy().into_owned();
        let ctx = egui::Context::default();
        let mut app = App::new(btu_jobs::Store { config_path: base.join("cfg").join("config.json") }, &ctx, false, false);
        // Expand all opens every folder as its list comes in, drawn or not.
        app.tree.expand_all(&root, &root, &ctx);
        let start = Instant::now();
        while app.tree.rows(&root, &root) < 1 + 40 + 40 * 5 {
            assert!(start.elapsed().as_secs() < 20, "the folders were never all read");
            app.tree.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut all = vec![root.clone()];
        for (_, a) in tree::subfolders(&root, false) {
            all.push(a.clone());
            all.extend(tree::subfolders(&a, false).into_iter().map(|(_, b)| b));
        }
        assert_eq!(all.len(), 241);
        let step = app.settings.explorer.side_row_height() + 1.0;
        let mut probe = Probe { root: root.clone(), shown: None, drawn: Vec::new(), ids: Default::default() };

        // At the top: the first rows only, and room for all of them.
        // (The second frame scrolls as far as the first one's height allows.)
        let (rows, height) = draw_tree(&mut app, &ctx, &mut probe, 0.0, 2, &all);
        assert!((height - (241.0 * step - 1.0)).abs() < 0.5, "tree is {height} high");
        let in_view = (300.0 / step).ceil() as usize;
        assert_eq!(rows, (0..in_view).collect::<Vec<_>>());

        // Scrolled into the middle: the rows there, from part way down one
        // folder's subfolders.
        let offset = 100.0 * step + 7.0;
        let (rows, _) = draw_tree(&mut app, &ctx, &mut probe, offset, 2, &all);
        let first = (offset / step).floor() as usize;
        let last = ((offset + 300.0) / step).ceil() as usize;
        // With the folders they are in (just above the view: one per level).
        let mut want: Vec<usize> = (first..last).collect();
        for i in first..last {
            let mut up = std::path::Path::new(&all[i]).parent();
            while let Some(p) = up {
                want.extend(all.iter().position(|a| std::path::Path::new(a) == p));
                up = p.parent();
            }
        }
        want.sort_unstable();
        want.dedup();
        assert_eq!(rows, want);
        assert!(rows.len() < last - first + 3);
        // Rows drawn before, drawn again further up or down.
        draw_tree(&mut app, &ctx, &mut probe, offset - 3.5 * step, 2, &all);
        draw_tree(&mut app, &ctx, &mut probe, 2.0 * step, 2, &all);

        // A folder waiting to be scrolled to is drawn where it is, out of
        // view: its row is what scrolls the tree.
        let deep = all[240].clone();
        probe.shown = Some(deep.clone());
        app.tree.reveal(&deep, &root, std::slice::from_ref(&root), true, &ctx);
        let (rows, _) = draw_tree(&mut app, &ctx, &mut probe, 0.0, 1, &all);
        assert!(rows.contains(&240), "{rows:?}");
        assert!(!app.tree.wants_scroll());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn environment_variables_expand() {
        let home = std::env::var("USERPROFILE").unwrap();
        assert_eq!(expand_env("%USERPROFILE%\\x"), format!("{home}\\x"));
        assert_eq!(expand_env("%NOPE_NOT_SET%"), "%NOPE_NOT_SET%");
    }

    #[test]
    fn dragged_tabs_stay_with_their_kind() {
        // Two pinned tabs, then three; each 100 wide from x = 0.
        let mut tabs: Vec<BTab> = (0..5).map(|_| BTab::new(Place::Page(Tab::Home))).collect();
        tabs[0].pinned = true;
        tabs[1].pinned = true;
        let slots: Vec<Rect> = (0..5).map(|k| Rect::from_min_size(egui::pos2(k as f32 * 100.0, 0.0), vec2(100.0, 40.0))).collect();
        // Unpinned tabs move among themselves, never in front of a pin.
        assert_eq!(drop_slot(&tabs, &slots, 4, 10.0), 2);
        assert_eq!(drop_slot(&tabs, &slots, 2, 380.0), 3);
        assert_eq!(drop_slot(&tabs, &slots, 2, 490.0), 4);
        assert_eq!(drop_slot(&tabs, &slots, 3, 320.0), 3);
        // Pinned ones only among the pinned.
        assert_eq!(drop_slot(&tabs, &slots, 0, 160.0), 1);
        assert_eq!(drop_slot(&tabs, &slots, 0, 490.0), 1);
        assert_eq!(drop_slot(&tabs, &slots, 1, 5.0), 0);
    }
}

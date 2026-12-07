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
use super::{App, Tab, commander, job_health, now_secs, tree};
use crate::settings::{Layout, SavedTab, Session};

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
}

impl BTab {
    pub(super) fn new(place: Place) -> BTab {
        BTab {
            panes: vec![Pane::new(place)],
            active: 0,
            split: 0.5,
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
        })
        .collect();
    Session { tabs, current: app.cur }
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
            }
        })
        .collect();
    if tabs.is_empty() {
        return;
    }
    app.cur = s.current.min(tabs.len() - 1);
    app.tabs = tabs;
    app.tab = app.pane().page;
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

fn go(app: &mut App, p: Place) {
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
        go(app, p);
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
        go(app, p);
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

/// Open a folder here or in a new tab.
pub fn open_folder(app: &mut App, dir: &str, new_tab: bool) {
    if new_tab {
        new(app, Place::Folder(dir.to_string()), false);
    } else {
        go(app, Place::Folder(dir.to_string()));
    }
}

/// Open a page (or folder) in a new tab, switching to it unless `behind`.
pub(super) fn new(app: &mut App, p: Place, behind: bool) {
    new_at(app, p, app.cur + 1, behind);
}

/// Open a page (or folder) in a new tab at `at` (clamped to the end),
/// switching to it unless `behind`.
pub(super) fn new_at(app: &mut App, p: Place, at: usize, behind: bool) {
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

fn tab_label(t: &BTab, page: Tab) -> (String, Option<String>, &'static str) {
    if page == Tab::Files {
        let ex = &t.panes[t.active].ex;
        (ex.title(), Some(ex.dir.clone()), icon::FOLDER)
    } else {
        let (ic, name, _) = page_info(page);
        (name.to_string(), None, ic)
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
                let w = (room / n as f32).clamp(90.0, 240.0);
                let mut switch_to = None;
                let mut close_it = None;
                for i in 0..n {
                    let page = if i == app.cur { app.tab } else { app.tabs[i].panes[app.tabs[i].active].page };
                    let (title, path, ic) = tab_label(&app.tabs[i], page);
                    let active = i == app.cur;
                    let (slot, _) = ui.allocate_exact_size(vec2(w, STRIP), Sense::hover());
                    let rect = Rect::from_min_max(slot.left_top() + vec2(0.0, 6.0), slot.right_bottom());
                    let r = ui.interact(rect, egui::Id::unique(("tab", i)), Sense::click());
                    hot.push(rect);
                    let p = ui.painter();
                    let rounding = egui::CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 };
                    if active {
                        p.rect_filled(rect, rounding, BG());
                    } else if r.hovered() {
                        p.rect_filled(rect.shrink2(vec2(0.0, 3.0)), 6, SURFACE());
                    }
                    let ir = Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), vec2(16.0, 16.0));
                    match &path {
                        Some(d) => app.icons.paint(p, ir, d, true, true),
                        None => {
                            p.text(ir.center(), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(14.0), if active { ACCENT() } else { MUTED() });
                        }
                    }
                    let close_r = Rect::from_center_size(rect.right_center() - vec2(16.0, 0.0), vec2(22.0, 22.0));
                    let text_r = Rect::from_min_max(rect.left_top() + vec2(34.0, 0.0), egui::pos2(close_r.left() - 2.0, rect.bottom()));
                    let col = if active { TEXT() } else { MUTED() };
                    let g = ui.painter().layout_no_wrap(title.clone(), egui::FontId::proportional(12.5), col);
                    ui.painter().with_clip_rect(text_r).galley(egui::pos2(text_r.left(), rect.center().y - g.size().y / 2.0), g, col);
                    let cr = ui.interact(close_r, egui::Id::unique(("tab_close", i)), Sense::click());
                    if active || r.hovered() || cr.hovered() {
                        if cr.hovered() {
                            ui.painter().rect_filled(close_r, 4, HOVER());
                        }
                        ui.painter().text(close_r.center(), egui::Align2::CENTER_CENTER, icon::CLOSE, egui::FontId::proportional(10.0), MUTED());
                    }
                    if cr.clicked() || r.middle_clicked() {
                        close_it = Some(i);
                    } else if r.clicked() {
                        switch_to = Some(i);
                    }
                    let r = r.on_hover_text(path.unwrap_or(title));
                    r.context_menu(|ui| {
                        if ui.button("Duplicate tab").clicked() {
                            let t = &app.tabs[i];
                            let pl = if page == Tab::Files { Place::Folder(t.panes[t.active].ex.dir.clone()) } else { Place::Page(page) };
                            app.tabs.insert(i + 1, BTab::new(pl));
                            if app.cur > i {
                                app.cur += 1;
                            }
                            ui.close();
                        }
                        if ui.button("Close tab").clicked() {
                            close_it = Some(i);
                            ui.close();
                        }
                    });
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
                if let Some(i) = close_it {
                    close(app, i);
                } else if let Some(i) = switch_to {
                    switch(app, i);
                }
            });
            window_buttons(ui, full, &mut hot);
        });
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
    if app.tab == Tab::Files {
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
                if nav_button(ui, app.tab == Tab::Files, icon::REFRESH, "Refresh (F5)").clicked() {
                    app.pane_mut().ex.reload();
                }
                ui.add_space(6.0);
                let search_w = if app.tab == Tab::Files { 260.0 } else { 0.0 };
                let addr_w = (ui.available_width() - search_w - 52.0).max(200.0);
                address_bar(app, ui, addr_w);
                if app.tab == Tab::Files {
                    ui.add_space(8.0);
                    search_box(app, ui, search_w);
                }
                ui.add_space(6.0);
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
            if app.tab == Tab::Files {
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

fn search_box(app: &mut App, ui: &mut egui::Ui, width: f32) {
    let title = app.pane().ex.title();
    let id = egui::Id::unique(("search", app.cur, app.tabs[app.cur].active));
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
                    .desired_width(width - 60.0)
                    .hint_text(format!("Search {title}")),
            );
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

fn section_head(ui: &mut egui::Ui, app: &mut App, key: &'static str, title: &str) -> bool {
    let open = !app.collapsed.contains(key);
    ui.add_space(10.0);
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
    /// A pinned folder's own icon ([`pin_glyph`]).
    Pin(&'a str),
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
}

/// One sidebar row, indented `depth` levels. `open` gives it a chevron;
/// `drop_on` makes it take dropped files.
#[allow(clippy::too_many_arguments)]
pub(super) fn side_row(ui: &mut egui::Ui, app: &mut App, depth: usize, open: Option<bool>, selected: bool, g: Glyph, text: &str, drop_on: Option<&str>, deco: &Deco) -> Row {
    let row_h = app.settings.explorer.side_row_height();
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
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
        Glyph::Pin(path) => {
            let bg = if selected {
                ACCENT_BG()
            } else if r.hovered() {
                SURFACE()
            } else {
                NAV()
            };
            pin_glyph(ui.painter(), ir, path, bg);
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
    clip.galley(at, gal, col);
    Row { r, toggled, dropped, mark }
}

/// `deletable`: offer Delete (not for a drive or a pinned folder itself).
fn folder_menu(r: &egui::Response, path: &str, pinned: bool, deletable: bool) -> Option<explorer::Act> {
    if explorer::shift_right_click(r) {
        return Some(explorer::Act::ShellMenu(vec![path.to_string()]));
    }
    let mut acts = Vec::new();
    r.context_menu(|ui| {
        ui.set_min_width(190.0);
        let p = || path.to_string();
        explorer::menu_item(ui, &mut acts, icon::ADD, "Open in new tab", explorer::Act::NewTab(p()));
        explorer::menu_item(ui, &mut acts, icon::SPLIT, "Open in other pane", explorer::Act::OtherPane(p()));
        if pinned {
            explorer::menu_item(ui, &mut acts, icon::UNPIN, "Unpin from sidebar", explorer::Act::Unpin(p()));
        }
        explorer::menu_item(ui, &mut acts, icon::TERMINAL, "Open in Terminal", explorer::Act::Terminal(p()));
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
    /// After it is drawn (and opened or closed): open the folder, menus,
    /// marks.
    fn row(&mut self, app: &mut App, ui: &mut egui::Ui, depth: usize, path: &str, sel: bool, row: Row);
}

/// A folder of a sidebar tree, with its subfolders below it when opened.
/// A click on the row opens the folder and expands it; on the folder
/// already shown it folds and unfolds it. With double click set, a click
/// only opens the folder and a double click folds and unfolds it.
pub(super) fn folder_tree(ui: &mut egui::Ui, app: &mut App, ctx: &egui::Context, f: &mut impl Folders, depth: usize, name: &str, path: &str) {
    let root = f.root().to_string();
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
    let expand = if app.settings.explorer.tree_double_click {
        row.r.double_clicked()
    } else {
        row.r.clicked() && (sel || !open)
    };
    if row.toggled || (expand && arrow.is_some()) {
        f.tree(app).toggle(&root, path, ctx);
    }
    f.row(app, ui, depth, path, sel, row);
    // Subfolders still being read show nothing (no placeholder row to jump
    // in and out); they appear when they are in.
    if open && let Some(kids) = f.tree(app).children(path, ctx).cloned() {
        for (n, p) in kids {
            folder_tree(ui, app, ctx, f, depth + 1, &n, &p);
        }
    }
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

    fn deco(&mut self, _: &mut App, _: &egui::Ui, _: usize, _: &str, _: &str) -> Deco {
        Deco::default()
    }

    fn drop(&self) -> bool {
        true
    }

    /// A pin shows our own icon, not the shell's.
    fn glyph<'p>(&self, depth: usize, path: &'p str) -> Glyph<'p> {
        if depth == 0 && self.pinned { Glyph::Pin(path) } else { Glyph::Shell(path) }
    }

    fn row(&mut self, app: &mut App, ui: &mut egui::Ui, depth: usize, path: &str, sel: bool, row: Row) {
        let root = depth == 0;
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
        if let Some(a) = folder_menu(&r, path, root && self.pinned, !root) {
            if matches!(a, explorer::Act::NewTab(_) | explorer::Act::OtherPane(_)) {
                app.tree_pick = Some(self.root.clone());
            }
            self.acts.push(a);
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

/// The sidebar: Home, pinned folders and drives (each a folder tree), the
/// backup pages, tools and settings.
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
                    if side_row(ui, app, 0, None, here == Place::Page(Tab::Home), Glyph::Font(icon::HOME), "Home", None, &Deco::default()).r.clicked() {
                        go(app, Place::Page(Tab::Home));
                    }
                    if section_head(ui, app, "pinned", "Pinned") {
                        for path in app.settings.pins.clone() {
                            let mut f = Places { here: &here, acts: &mut acts, pinned: true, hover: path.clone(), usage: None, root: path.clone() };
                            folder_tree(ui, app, ctx, &mut f, 0, &folder_title(&path), &path);
                        }
                    }
                    if section_head(ui, app, "drives", "Drives") {
                        let ds = app.drives.clone();
                        for d in ds.iter().filter(|d| d.total.is_some()) {
                            let (hover, usage) = match (d.free, d.total) {
                                (Some(f), Some(t)) if t > 0 => (format!("{} free of {}", human_bytes(f), human_bytes(t)), Some(1.0 - f as f32 / t as f32)),
                                _ => (String::new(), None),
                            };
                            let mut f = Places { here: &here, acts: &mut acts, pinned: false, hover, usage, root: d.root.clone() };
                            folder_tree(ui, app, ctx, &mut f, 0, &folder_title(&d.root), &d.root);
                        }
                    }
                    for (key, title, pages) in [("backup", "Backup", &BACKUP_PAGES[..]), ("tools", "Tools", &TOOL_PAGES[..])] {
                        if section_head(ui, app, key, title) {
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

/// The Home page: pinned folders, drives and how the backups are doing
/// above, the history filling the rest.
pub fn home(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let mut acts = Vec::new();
    let top = (ui.available_height() * 0.45).max(120.0);
    egui::ScrollArea::vertical().id_salt("home_top").max_height(top).auto_shrink([false, true]).show(ui, |ui| {
        ui.add_space(6.0);
        ui.label(RichText::new("Quick access").size(15.0).family(style::semibold()));
        ui.add_space(6.0);
        let folders: Vec<(String, String)> = app.settings.pins.iter().map(|p| (folder_title(p), p.clone())).collect();
        if folders.is_empty() {
            ui.label(RichText::new("Nothing pinned. Right-click a folder and pick Pin to sidebar.").color(MUTED()));
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 10.0);
            for (name, path) in &folders {
                let r = card_click(ui, vec2(210.0, 62.0), |ui, rect| {
                    let ir = Rect::from_center_size(rect.left_center() + vec2(26.0, 0.0), vec2(24.0, 24.0));
                    let hovered = ui.rect_contains_pointer(rect);
                    pin_glyph(ui.painter(), ir, path, if hovered { HOVER() } else { SURFACE() });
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
                if let Some(a) = folder_menu(&r, path, true, false) {
                    acts.push(a);
                }
            }
        });
        ui.add_space(14.0);
        ui.label(RichText::new("Drives and backups").size(15.0).family(style::semibold()));
        ui.add_space(6.0);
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

/// What a pinned folder is, by its name: its glyph and colour.
fn pin_kind(path: &str) -> (&'static str, Color32) {
    let name = path.trim_end_matches('\\').rsplit('\\').next().unwrap_or("").to_lowercase();
    if name.len() == 2 && name.ends_with(':') {
        return (icon::DRIVE, Color32::from_rgb(150, 160, 176));
    }
    match name.as_str() {
        "desktop" => (icon::MONITOR, Color32::from_rgb(86, 156, 240)),
        "downloads" => (icon::DOWNLOAD, Color32::from_rgb(64, 186, 128)),
        "documents" => (icon::DOCUMENT, Color32::from_rgb(132, 150, 230)),
        "pictures" => (icon::PHOTO, Color32::from_rgb(52, 186, 196)),
        "music" => (icon::MUSIC, Color32::from_rgb(234, 104, 150)),
        "videos" => (icon::VIDEO, Color32::from_rgb(170, 120, 236)),
        _ => (icon::FOLDER, Color32::from_rgb(240, 186, 70)),
    }
}

/// A pinned folder's own icon: a glyph for what it is, and its drive
/// letter on a small badge at the bottom right corner. `bg` is what it is
/// drawn on (it rings the badge).
pub(super) fn pin_glyph(p: &egui::Painter, rect: Rect, path: &str, bg: Color32) {
    let (g, c) = pin_kind(path);
    let s = rect.height();
    p.text(rect.center() - vec2(s * 0.1, s * 0.1), egui::Align2::CENTER_CENTER, g, egui::FontId::proportional(s * 0.86), c);
    let letter = path.chars().next().filter(|l| l.is_ascii_alphabetic() && path[1..].starts_with(':'));
    let Some(l) = letter else { return };
    let font = egui::FontId::new((s * 0.52).max(8.0), style::semibold());
    let gal = p.layout_no_wrap(l.to_ascii_uppercase().to_string(), font, Color32::WHITE);
    let size = vec2(gal.size().x + s * 0.22, gal.size().y.min(s * 0.62)).max(vec2(s * 0.56, 0.0));
    let badge = Rect::from_min_size(rect.right_bottom() + vec2(s * 0.2, s * 0.15) - size, size);
    // Cut out of the glyph by a ring of the background.
    p.rect_filled(badge.expand(1.0), 3, bg);
    p.rect_filled(badge, 3, c.gamma_multiply(0.85));
    p.galley(badge.center() - gal.size() / 2.0, gal, Color32::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadcrumbs_from_the_drive_down() {
        let c = crumbs("C:\\Users\\me");
        let paths: Vec<_> = c.iter().map(|x| x.1.as_str()).collect();
        assert_eq!(paths, ["C:\\", "C:\\Users", "C:\\Users\\me"]);
        assert_eq!(c[2].0, "me");
    }

    #[test]
    fn environment_variables_expand() {
        let home = std::env::var("USERPROFILE").unwrap();
        assert_eq!(expand_env("%USERPROFILE%\\x"), format!("{home}\\x"));
        assert_eq!(expand_env("%NOPE_NOT_SET%"), "%NOPE_NOT_SET%");
    }
}

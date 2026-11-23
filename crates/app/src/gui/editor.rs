//! The Jobs tab: the jobs on the left; the chosen job on the right, split
//! into sections (files, skip, schedule, destination, options) picked from
//! a row of tabs. Everything is in the window itself; nothing floats over it.

use btu_core::Ignore;
use btu_core::ignore::parse_size;
use btu_jobs::selection::{Selection, within};
use btu_jobs::typescan::TypeStat;
use btu_jobs::{Job, Kind, Retention, Schedule, Vss};
use egui::{self, Color32, Margin, RichText, Sense, Stroke};

use super::files::{self, Action};
use super::style::{self, ACCENT, ACCENT_BG, MUTED, RED, SURFACE, SURFACE2, icon};
use super::{App, Done, PickTarget, TypesFor, job_health, now_secs, picker, schedule, skip};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Files,
    Skip,
    Schedule,
    Destination,
    Options,
}

impl Section {
    pub fn parse(s: &str) -> Option<Section> {
        Some(match s {
            "files" => Section::Files,
            "skip" | "exclusions" => Section::Skip,
            "schedule" => Section::Schedule,
            "destination" => Section::Destination,
            "options" => Section::Options,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Section::Files => "files",
            Section::Skip => "skip",
            Section::Schedule => "schedule",
            Section::Destination => "destination",
            Section::Options => "options",
        }
    }
}

pub struct Editor {
    /// The job as saved (`None` for a new job), to tell unsaved changes.
    saved: Option<Job>,
    name: String,
    kind: Kind,
    /// Sources and skipped paths, edited in the tree.
    pub sel: Selection,
    pub destination: String,
    pub skip: skip::Edit,
    pub sched: schedule::Edit,
    watch: bool,
    catch_up: bool,
    skip_on_battery: bool,
    shared_skip: bool,
    retention: Retention,
    keep_deleted: bool,
    test_restore: u32,
    verify: bool,
    full_verify_days: u32,
    vss: Vss,
    enabled: bool,
    error: Option<String>,
    confirm_delete: bool,
    /// Another job was clicked while this one has unsaved changes.
    switch_to: Option<Option<String>>,
    tree: files::Tree,
    /// The Exclusions section has already scrolled its tree to the job.
    excl_seen: bool,
    pub section: Section,
    /// File types found in the job's folders.
    pub found: Option<Vec<TypeStat>>,
}

impl Editor {
    pub fn new(job: Option<Job>) -> Editor {
        let mut ed = match job.clone() {
            Some(j) => Editor {
                saved: None,
                name: j.name.clone(),
                kind: j.kind,
                sel: j.selection(),
                destination: j.destination,
                skip: skip::Edit::new(&j.skip_types, &j.exclude, j.max_size),
                sched: schedule::Edit::new(&j.schedule),
                watch: j.watch,
                catch_up: j.catch_up,
                skip_on_battery: j.skip_on_battery,
                shared_skip: j.shared_skip,
                retention: j.retention,
                keep_deleted: j.keep_deleted,
                test_restore: j.test_restore,
                verify: j.verify,
                full_verify_days: j.full_verify_days,
                vss: j.vss,
                enabled: j.enabled,
                error: None,
                confirm_delete: false,
                switch_to: None,
                tree: files::Tree::default(),
                excl_seen: false,
                section: Section::Files,
                found: None,
            },
            None => Editor {
                saved: None,
                name: String::new(),
                kind: Kind::Versioned,
                sel: Selection::default(),
                destination: String::new(),
                skip: skip::Edit::new(&[], &[], None),
                sched: schedule::Edit::new(&Schedule::Daily { times: vec![2 * 60] }),
                watch: false,
                catch_up: true,
                skip_on_battery: false,
                shared_skip: true,
                // Keep the latest few as well as one a day, so a second run
                // today doesn't replace the first.
                retention: Retention {
                    last: 10,
                    daily: 7,
                    weekly: 4,
                    monthly: 12,
                    ..Default::default()
                },
                keep_deleted: true,
                test_restore: 20,
                verify: true,
                full_verify_days: 30,
                vss: Vss::Auto,
                enabled: true,
                error: None,
                confirm_delete: false,
                switch_to: None,
                tree: files::Tree::default(),
                excl_seen: false,
                section: Section::Destination,
                found: None,
            },
        };
        // Compare against the job as this editor would write it, so an
        // untouched job never counts as changed.
        if job.is_some() {
            ed.saved = ed.build().ok();
            if ed.saved.is_none() {
                ed.saved = job;
            }
        }
        ed.tree.reveal(&ed.sel);
        ed
    }

    fn is_new(&self) -> bool {
        self.saved.is_none()
    }

    /// Unsaved changes?
    pub fn dirty(&self) -> bool {
        match &self.saved {
            Some(s) => self.build().ok().as_ref() != Some(s),
            None => true,
        }
    }

    fn build(&self) -> Result<Job, String> {
        self.skip.check()?;
        let versioned = self.kind == Kind::Versioned;
        let job = Job {
            name: self.name.trim().to_string(),
            kind: self.kind,
            sources: self.sel.sources.clone(),
            // Only skips inside a source mean anything.
            skip: self.skips(),
            skip_types: self.skip.types.clone(),
            destination: self.destination.trim().to_string(),
            exclude: self.skip.rules(),
            max_size: self.skip.max_size(),
            schedule: self.sched.build()?,
            watch: self.watch,
            catch_up: self.catch_up,
            skip_on_battery: self.skip_on_battery,
            shared_skip: self.shared_skip,
            retention: if versioned {
                self.retention
            } else {
                Retention::default()
            },
            keep_deleted: self.keep_deleted,
            test_restore: if versioned { self.test_restore } else { 0 },
            verify: versioned && self.verify,
            full_verify_days: if versioned { self.full_verify_days } else { 0 },
            vss: if versioned { self.vss } else { Vss::Auto },
            enabled: self.enabled,
        };
        job.validate()?;
        Ok(job)
    }

    /// Skipped paths that are inside a source.
    fn skips(&self) -> Vec<String> {
        self.sel
            .skip
            .iter()
            .filter(|k| self.sel.sources.iter().any(|s| within(k, s)))
            .cloned()
            .collect()
    }

    /// Tick or untick a path in the tree. Mirror and sync jobs have exactly
    /// one source, so ticking a folder outside it makes that the source.
    pub fn tick(&mut self, path: &str, on: bool) {
        if on && self.kind != Kind::Versioned && self.sel.source_of(path).is_none() {
            self.sel = Selection::default();
        }
        self.sel.set(path, on, &files::children);
    }

    /// Leave a path out. It has to be inside a folder the job backs up.
    pub fn skip_path(&mut self, path: &str) -> Result<(), String> {
        if self.sel.source_of(path).is_none() {
            return Err(format!("{path} isn't inside a folder this job backs up"));
        }
        self.sel.set(path, false, &files::children);
        Ok(())
    }

    /// The folders to look for file types in, each with its skipped paths.
    pub fn scan_roots(&self) -> Vec<(std::path::PathBuf, Ignore)> {
        roots(&self.sel)
    }
}

/// Each source with only its skipped paths as rules (file types and
/// patterns are left in, so the scan shows them too).
pub fn roots(sel: &Selection) -> Vec<(std::path::PathBuf, Ignore)> {
    sel.sources
        .iter()
        .map(|s| {
            let mut ig = Ignore::new();
            for r in sel.rules_for(s) {
                let _ = ig.add(&r);
            }
            (std::path::PathBuf::from(s), ig)
        })
        .collect()
}

/// Open the Jobs tab on a job (`None`: a new one), unless the open one has
/// unsaved changes: then ask first.
pub fn open(app: &mut App, name: Option<&str>) {
    app.tab = super::Tab::Jobs;
    if let Some(ed) = app.editor.as_mut()
        && ed.dirty()
        && ed.saved.as_ref().map(|j| j.name.as_str()) != name
    {
        ed.switch_to = Some(name.map(str::to_owned));
        return;
    }
    let job = name.and_then(|n| app.cfg.jobs.iter().find(|j| j.name == n).cloned());
    app.editor = Some(Editor::new(job));
}

/// Open a job straight at one section.
pub fn open_at(app: &mut App, name: &str, section: Section) {
    open(app, Some(name));
    if let Some(ed) = app.editor.as_mut()
        && ed.original_name() == Some(name)
    {
        ed.section = section;
    }
}

pub const SCAN_TITLE: &str = "Looking for file types";

/// Count the file types in the open job's folders, in the background.
pub fn start_scan(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let roots = ed.scan_roots();
    if roots.is_empty() {
        return Err("Tick some folders first".into());
    }
    spawn_scan(app, ctx, roots, TypesFor::Job);
    Ok("scanning".into())
}

pub fn spawn_scan(
    app: &mut App,
    ctx: &egui::Context,
    roots: Vec<(std::path::PathBuf, Ignore)>,
    target: TypesFor,
) {
    app.spawn(ctx, SCAN_TITLE, None, move |set, cancel| {
        let found = btu_jobs::typescan::scan_types(&roots, cancel, &mut |n| {
            set(format!("{n} files looked at"))
        });
        Done::Types(target, found)
    });
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    if app.editor.is_none() {
        let first = app.cfg.jobs.first().cloned();
        app.editor = Some(Editor::new(first));
    }
    job_list(app, ui);

    let mut save = false;
    let mut revert = false;
    let mut delete = false;
    let mut run = false;
    let mut scan = false;
    let mut open_shared = false;
    let busy = app.busy();
    let scanning = app.task.as_ref().is_some_and(|t| t.title == SCAN_TITLE);
    let shared_n = app.cfg.skip.types.len()
        + app.cfg.skip.exclude.len()
        + app.cfg.skip.paths.len()
        + usize::from(app.cfg.skip.max_size.is_some());
    let last = app
        .editor
        .as_ref()
        .and_then(|e| e.original_name())
        .and_then(|n| app.state.last.get(n))
        .map(|r| r.started);
    let drops = std::mem::take(&mut app.drops);
    let Some(ed) = app.editor.as_mut() else { return };

    // Unsaved changes and another job was clicked.
    let mut switch: Option<(Option<String>, bool)> = None;
    if let Some(to) = ed.switch_to.clone() {
        egui::Panel::top("unsaved_prompt").show(ui, |ui| {
            egui::Frame::new()
                .fill(Color32::from_rgb(70, 54, 20))
                .corner_radius(8)
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(icon::WARNING).color(style::AMBER).size(18.0));
                        ui.label(
                            RichText::new(format!(
                                "Unsaved changes in '{}'",
                                if ed.name.is_empty() { "New job" } else { &ed.name }
                            ))
                            .strong(),
                        );
                        if style::primary(ui, true, icon::SAVE, "Save").clicked() {
                            switch = Some((to.clone(), true));
                        }
                        if style::danger(ui, false, icon::DELETE, "Throw away").clicked() {
                            switch = Some((to.clone(), false));
                        }
                        if style::button(ui, icon::EDIT, "Keep editing").clicked() {
                            ed.switch_to = None;
                        }
                    });
                });
            ui.add_space(6.0);
        });
    }

    // Bottom bar: save, undo, remove.
    egui::Panel::bottom("job_actions").show(ui, |ui| {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let dirty = ed.dirty();
            if style::primary(ui, dirty, icon::SAVE, "Save").clicked() {
                save = true;
            }
            if !ed.is_new()
                && ui
                    .add_enabled(dirty, egui::Button::new(style::label(icon::UNDO, "Undo changes")))
                    .clicked()
            {
                revert = true;
            }
            if let Some(e) = &ed.error {
                ui.colored_label(RED, style::label(icon::WARNING, e));
            } else if let Err(e) = ed.build() {
                ui.colored_label(style::AMBER, style::label(icon::WARNING, &e));
            } else if dirty && !ed.is_new() {
                style::badge(ui, "Unsaved", Color32::WHITE, Color32::from_rgb(120, 90, 30));
            }
            if !ed.is_new() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ed.confirm_delete {
                        if style::button(ui, icon::CLOSE, "Cancel").clicked() {
                            ed.confirm_delete = false;
                        }
                        if style::danger(ui, true, icon::DELETE, "Remove job (backups stay)")
                            .clicked()
                        {
                            delete = true;
                        }
                    } else if style::danger(ui, false, icon::DELETE, "Remove job").clicked() {
                        ed.confirm_delete = true;
                    }
                });
            }
        });
        ui.add_space(4.0);
    });

    // Header: name, on/off, run; then the section tabs.
    egui::Panel::top("job_header").show(ui, |ui| {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut ed.name)
                    .hint_text("Job name")
                    .font(egui::FontId::new(20.0, style::semibold()))
                    .desired_width(340.0)
                    .margin(Margin::symmetric(8, 4)),
            );
            ui.add_space(8.0);
            let (ic, word) = kind_word(ed.kind);
            style::badge(ui, &style::label(ic, word), MUTED, SURFACE2);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !ed.is_new() {
                    let can = !busy && !ed.dirty();
                    if style::primary(ui, can, icon::PLAY, "Run now")
                        .on_disabled_hover_text(if busy { "Busy" } else { "Save first" })
                        .clicked()
                    {
                        run = true;
                    }
                }
                ui.add_space(8.0);
                style::switch_row(ui, &mut ed.enabled, icon::POWER, "On");
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let files_sub = match ed.sel.sources.len() {
                0 => ("Nothing ticked".to_string(), true),
                1 => ("1 folder".to_string(), false),
                n => (format!("{n} folders"), false),
            };
            let skip_n = ed.skip.count() + ed.skips().len();
            let skip_sub = if ed.shared_skip && shared_n > 0 {
                format!("{skip_n} + {shared_n} shared")
            } else {
                format!("{skip_n} things")
            };
            let sched_sub = ed
                .sched
                .build()
                .map(|s| s.describe())
                .unwrap_or_else(|e| e.trim_start_matches("Schedule: ").to_string());
            let dest_sub = if ed.destination.trim().is_empty() {
                ("Not set".to_string(), true)
            } else {
                (short_path(&ed.destination), false)
            };
            let opt_sub = match ed.kind {
                Kind::Versioned => {
                    let r = ed.retention;
                    let mut parts = Vec::new();
                    for (n, w) in [
                        (r.last, "last"),
                        (r.hourly, "hourly"),
                        (r.daily, "daily"),
                        (r.weekly, "weekly"),
                        (r.monthly, "monthly"),
                        (r.yearly, "yearly"),
                    ] {
                        if n > 0 {
                            parts.push(format!("{n} {w}"));
                        }
                    }
                    if parts.is_empty() {
                        "Keep all versions".to_string()
                    } else {
                        format!("Keep {}", parts.join(", "))
                    }
                }
                _ if ed.keep_deleted => "Undo bin on".to_string(),
                _ => "Undo bin off".to_string(),
            };
            for (s, ic, title, (sub, warn)) in [
                (Section::Destination, icon::DRIVE, "Destination", dest_sub),
                (Section::Files, icon::FOLDER, "Files", files_sub),
                (Section::Skip, icon::BLOCK, "Exclusions", (skip_sub, false)),
                (Section::Schedule, icon::CALENDAR, "Schedule", (sched_sub, false)),
                (Section::Options, icon::SETTINGS, "Options", (opt_sub, false)),
            ] {
                if section_tab(ui, ed.section == s, ic, title, &sub, warn).clicked() {
                    ed.section = s;
                }
            }
        });
        ui.add_space(8.0);
    });

    egui::CentralPanel::default().show(ui, |ui| {
        ui.add_space(4.0);
        if ed.section != Section::Skip {
            ed.excl_seen = false;
        }
        match ed.section {
            Section::Files => {
                for p in &drops {
                    ed.tick(p, true);
                }
                what_to_back_up(ed, &mut app.picker, ui);
            }
            Section::Skip => {
                if !ed.excl_seen {
                    ed.tree.open_sources(&ed.sel);
                    ed.excl_seen = true;
                }
                let mut errors = Vec::new();
                let paths = ed.skips();
                let mut acts = skip::show(
                    ui,
                    &mut ed.skip,
                    skip::Ctx {
                        paths: &paths,
                        tree: Some((&mut ed.tree, &ed.sel)),
                        shared: Some((&mut ed.shared_skip, shared_n)),
                        found: ed.found.as_deref(),
                        scanning,
                        picker: &mut app.picker,
                        target: PickTarget::JobSkip,
                        start: ed.sel.sources.first().map_or("", String::as_str),
                        scan_label: "Found in this job",
                    },
                );
                acts.extend(drops.iter().cloned().map(skip::Act::AddPath));
                for a in acts {
                    match a {
                        skip::Act::AddPath(p) => {
                            if let Err(e) = ed.skip_path(&p) {
                                errors.push(e);
                            }
                        }
                        skip::Act::Set(p, on) => ed.tick(&p, on),
                        skip::Act::RemovePath(p) => ed.tick(&p, true),
                        skip::Act::Reveal(p) => ed.tree.reveal_path(&p),
                        skip::Act::Scan => scan = true,
                        skip::Act::OpenShared => open_shared = true,
                    }
                }
                if let Some(e) = errors.pop() {
                    ed.error = Some(e);
                }
            }
            Section::Schedule => {
                egui::ScrollArea::vertical()
                    .id_salt("schedule_scroll")
                    .show(ui, |ui| {
                        schedule::show(
                            ui,
                            &mut ed.sched,
                            schedule::Extras {
                                watch: &mut ed.watch,
                                catch_up: &mut ed.catch_up,
                                skip_on_battery: &mut ed.skip_on_battery,
                                last,
                            },
                            now_secs(),
                        );
                    });
            }
            Section::Destination => {
                egui::ScrollArea::vertical()
                    .id_salt("dest_scroll")
                    .show(ui, |ui| destination(ed, &mut app.picker, ui));
            }
            Section::Options => {
                egui::ScrollArea::vertical()
                    .id_salt("options_scroll")
                    .show(ui, |ui| options(ed, ui));
            }
        }
    });

    if let Some((to, keep)) = switch {
        if keep && let Err(e) = save_editor(app) {
            if let Some(ed) = app.editor.as_mut() {
                ed.error = Some(e);
                ed.switch_to = None;
            }
            return;
        }
        app.editor = None;
        open(app, to.as_deref());
        return;
    }
    if revert {
        let saved = app.editor.as_ref().and_then(|e| e.saved.clone());
        let section = app.editor.as_ref().map(|e| e.section);
        let name = saved.map(|j| j.name);
        let job = name.and_then(|n| app.cfg.jobs.iter().find(|j| j.name == n).cloned());
        let mut ed = Editor::new(job);
        if let Some(s) = section {
            ed.section = s;
        }
        app.editor = Some(ed);
    }
    if delete && let Err(e) = delete_job(app) {
        app.toast(e, false);
    }
    if save
        && let Err(e) = save_editor(app)
        && let Some(ed) = app.editor.as_mut()
    {
        ed.error = Some(e);
    }
    if run && let Some(job) = app.editor.as_ref().and_then(|e| e.saved.clone()) {
        app.run_jobs(ctx, vec![job]);
    }
    if scan && let Err(e) = start_scan(app, ctx) {
        app.toast(e, false);
    }
    if open_shared {
        app.tab = super::Tab::Skip;
    }
}

fn kind_word(k: Kind) -> (&'static str, &'static str) {
    match k {
        Kind::Versioned => (icon::LIBRARY, "Keeps versions"),
        Kind::Mirror => (icon::COPY, "Exact copy"),
        Kind::Sync => (icon::SYNC, "Two-way sync"),
    }
}

/// `E:\Backups\docs` -> `E:\…\docs`.
fn short_path(p: &str) -> String {
    let p = p.trim();
    let parts: Vec<&str> = p.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        p.to_string()
    } else {
        format!("{}\\…\\{}", parts[0], parts[parts.len() - 1])
    }
}

/// One of the section tabs: an icon, a word and a short summary below.
fn section_tab(
    ui: &mut egui::Ui,
    selected: bool,
    ic: &str,
    title: &str,
    sub: &str,
    warn: bool,
) -> egui::Response {
    let fill = if selected { ACCENT_BG } else { SURFACE };
    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(
            1.0,
            if selected { ACCENT } else { style::BORDER },
        ))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.set_min_width(150.0);
            ui.set_max_width(260.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(ic).size(16.0).color(if selected {
                        Color32::WHITE
                    } else {
                        ACCENT
                    }));
                    ui.label(RichText::new(title).family(style::semibold()).size(15.0));
                });
                ui.add(
                    egui::Label::new(RichText::new(sub).size(12.5).color(if warn {
                        style::AMBER
                    } else {
                        MUTED
                    }))
                    .truncate(),
                );
            });
        })
        .response
        .interact(Sense::click());
    if resp.hovered() && !selected {
        ui.painter().rect_stroke(
            resp.rect,
            10,
            Stroke::new(1.0, MUTED),
            egui::StrokeKind::Inside,
        );
    }
    resp
}

/// The jobs, with their health, and "New job".
fn job_list(app: &mut App, ui: &mut egui::Ui) {
    let now = now_secs();
    let current = app
        .editor
        .as_ref()
        .map(|e| e.saved.as_ref().map(|j| j.name.clone()));
    let mut pick: Option<Option<String>> = None;
    egui::Panel::left("job_list")
        .default_size(270.0)
        .min_size(220.0)
        .show(ui, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Jobs").family(style::semibold()).size(18.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::primary(ui, true, icon::ADD, "New job").clicked() {
                        pick = Some(None);
                    }
                });
            });
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("job_list_scroll")
                .show(ui, |ui| {
                    if current == Some(None) {
                        job_card(
                            ui,
                            true,
                            MUTED,
                            "New job",
                            icon::ADD,
                            "Not saved yet",
                            None,
                        );
                    }
                    for j in &app.cfg.jobs {
                        let (color, health) = job_health(j, &app.state, now);
                        let selected = current.as_ref() == Some(&Some(j.name.clone()));
                        let next = btu_jobs::next_run(j, &app.state, now).map(|t| {
                            if t <= now + 30 {
                                "Due now".to_string()
                            } else {
                                format!("Next: {}", schedule::when(t, now))
                            }
                        });
                        let (ic, _) = kind_word(j.kind);
                        let r = job_card(
                            ui,
                            selected,
                            color,
                            &j.name,
                            ic,
                            &j.schedule.describe(),
                            next.as_deref(),
                        )
                        .on_hover_text(health);
                        super::menu::job_menu(&r, &j.name, j.enabled);
                        if r.clicked() && !selected {
                            pick = Some(Some(j.name.clone()));
                        }
                    }
                });
        });
    if let Some(p) = pick {
        open(app, p.as_deref());
    }
}

fn job_card(
    ui: &mut egui::Ui,
    selected: bool,
    dot: Color32,
    name: &str,
    ic: &str,
    line: &str,
    next: Option<&str>,
) -> egui::Response {
    let r = egui::Frame::new()
        .fill(if selected { ACCENT_BG } else { SURFACE })
        .stroke(Stroke::new(
            1.0,
            if selected { ACCENT } else { style::BORDER },
        ))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                style::dot(ui, dot, 5.0);
                ui.add(
                    egui::Label::new(RichText::new(name).family(style::semibold()).size(15.0))
                        .truncate(),
                );
            });
            ui.add(
                egui::Label::new(RichText::new(style::label(ic, line)).size(12.5).color(MUTED))
                    .truncate(),
            );
            if let Some(n) = next {
                ui.label(
                    RichText::new(style::label(icon::CLOCK, n))
                        .size(12.5)
                        .color(MUTED),
                );
            }
        })
        .response
        .interact(Sense::click());
    if r.hovered() && !selected {
        ui.painter()
            .rect_stroke(r.rect, 10, Stroke::new(1.0, MUTED), egui::StrokeKind::Inside);
    }
    ui.add_space(4.0);
    r
}

/// Type and destination.
fn destination(ed: &mut Editor, pick: &mut Option<picker::Picker>, ui: &mut egui::Ui) {
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::SLIDERS, "Kind of backup");
        ui.horizontal(|ui| {
            for (k, ic, title, sub) in [
                (Kind::Versioned, icon::LIBRARY, "Keep versions", "Every change kept, go back to any day"),
                (Kind::Mirror, icon::COPY, "Exact copy", "Destination matches the source"),
                (Kind::Sync, icon::SYNC, "Two-way sync", "Changes go both ways"),
            ] {
                let sel = ed.kind == k;
                let r = egui::Frame::new()
                    .fill(if sel { ACCENT_BG } else { style::FIELD })
                    .stroke(Stroke::new(
                        if sel { 2.0 } else { 1.0 },
                        if sel { ACCENT } else { style::BORDER },
                    ))
                    .corner_radius(10)
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(230.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(ic).size(28.0).color(if sel {
                                Color32::WHITE
                            } else {
                                ACCENT
                            }));
                            ui.label(RichText::new(title).family(style::semibold()).size(16.0));
                            ui.label(RichText::new(sub).size(12.5).color(MUTED));
                        });
                    })
                    .response
                    .interact(Sense::click());
                if r.hovered() && !sel {
                    ui.painter().rect_stroke(
                        r.rect,
                        10,
                        Stroke::new(1.0, MUTED),
                        egui::StrokeKind::Inside,
                    );
                }
                if r.clicked() {
                    ed.kind = k;
                    if k != Kind::Versioned && ed.sel.sources.len() > 1 {
                        ed.sel.sources.truncate(1);
                    }
                }
            }
        });
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(
            ui,
            icon::DRIVE,
            match ed.kind {
                Kind::Versioned => "Save backups in",
                Kind::Mirror => "Copy to",
                Kind::Sync => "Keep in sync with",
            },
        );
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut ed.destination)
                    .hint_text(r"E:\Backups")
                    .desired_width(460.0)
                    .margin(Margin::symmetric(8, 5)),
            );
            picker::button(pick, ui, PickTarget::EditorDest, &ed.destination);
        });
        if let Some(p) = picker::inline(pick, ui, PickTarget::EditorDest) {
            ed.destination = p;
        }
        let free = free_space(&ed.destination);
        if let Some((free, total)) = free {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::DRIVE).color(MUTED));
                style::bar(ui, 220.0, 1.0 - free as f32 / total.max(1) as f32, ACCENT);
                ui.label(
                    RichText::new(format!(
                        "{} free of {}",
                        btu_scan::human_bytes(free),
                        btu_scan::human_bytes(total)
                    ))
                    .color(MUTED),
                );
            });
        }
    });
}

/// Free and total bytes on the drive holding `path`, if it can be found.
fn free_space(path: &str) -> Option<(u64, u64)> {
    let p = path.trim();
    if p.len() < 2 {
        return None;
    }
    let drives = btu_scan::drives::list();
    let d = drives
        .iter()
        .filter(|d| p.to_lowercase().starts_with(&d.root.to_lowercase()))
        .max_by_key(|d| d.root.len())?;
    Some((d.free?, d.total?))
}

/// Versions kept, checks, open files, safety.
fn options(ed: &mut Editor, ui: &mut egui::Ui) {
    if ed.kind == Kind::Versioned {
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::HISTORY, "Versions to keep");
            ui.horizontal(|ui| {
                for (label, v) in [
                    ("Latest", &mut ed.retention.last),
                    ("Hourly", &mut ed.retention.hourly),
                    ("Daily", &mut ed.retention.daily),
                    ("Weekly", &mut ed.retention.weekly),
                    ("Monthly", &mut ed.retention.monthly),
                    ("Yearly", &mut ed.retention.yearly),
                ] {
                    egui::Frame::new()
                        .fill(style::FIELD)
                        .corner_radius(10)
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.set_width(72.0);
                                style::caption(ui, label);
                                ui.add(
                                    egui::DragValue::new(v)
                                        .range(0..=999)
                                        .speed(0.2)
                                        .custom_formatter(|n, _| {
                                            if n == 0.0 { "–".into() } else { format!("{n}") }
                                        }),
                                );
                            });
                        });
                }
            });
            ui.horizontal(|ui| {
                for (text, r) in [
                    (
                        "A week",
                        Retention {
                            daily: 7,
                            ..Default::default()
                        },
                    ),
                    (
                        "A month",
                        Retention {
                            daily: 7,
                            weekly: 4,
                            ..Default::default()
                        },
                    ),
                    (
                        "A year",
                        Retention {
                            daily: 7,
                            weekly: 4,
                            monthly: 12,
                            ..Default::default()
                        },
                    ),
                    (
                        "Years",
                        Retention {
                            daily: 7,
                            weekly: 4,
                            monthly: 12,
                            yearly: 10,
                            ..Default::default()
                        },
                    ),
                    ("Everything", Retention::default()),
                ] {
                    if ui
                        .add(egui::Button::new(text).selected(ed.retention == r))
                        .clicked()
                    {
                        ed.retention = r;
                    }
                }
            });
        });
        ui.add_space(10.0);
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::DONE, "Check after each run");
            ui.horizontal(|ui| {
                let mut on = ed.test_restore > 0;
                if style::switch_row(ui, &mut on, "", "Test-restore").changed() {
                    ed.test_restore = if on { 20 } else { 0 };
                }
                ui.add_enabled_ui(on, |ui| {
                    ui.add(egui::DragValue::new(&mut ed.test_restore).range(0..=10_000));
                    ui.label(RichText::new("random files").color(MUTED));
                });
            });
            ui.horizontal(|ui| {
                style::switch_row(ui, &mut ed.verify, "", "Verify");
                ui.label(RichText::new("every chunk the snapshots need is there").color(MUTED));
            });
            ui.horizontal(|ui| {
                let mut on = ed.full_verify_days > 0;
                if style::switch_row(ui, &mut on, "", "Full verify").changed() {
                    ed.full_verify_days = if on { 30 } else { 0 };
                }
                ui.add_enabled_ui(on, |ui| {
                    ui.label(RichText::new("re-read all data every").color(MUTED));
                    ui.add(egui::DragValue::new(&mut ed.full_verify_days).range(0..=3650));
                    ui.label(RichText::new("days").color(MUTED));
                });
            });
        });
        ui.add_space(10.0);
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::KEY, "Open and locked files");
            style::segmented(
                ui,
                &mut ed.vss,
                &[
                    (Vss::Auto, icon::SHIELD, "Shadow copy when possible"),
                    (Vss::Require, icon::SHIELD, "Always shadow copy"),
                    (Vss::Off, icon::CLOSE, "Never"),
                ],
            );
        });
    } else {
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::SHIELD, "Safety");
            style::switch_row(
                ui,
                &mut ed.keep_deleted,
                icon::DELETE,
                "Keep replaced and deleted files in .btu-deleted",
            );
        });
    }
}

/// The tree, with what is in and what is left out underneath.
fn what_to_back_up(ed: &mut Editor, pick: &mut Option<picker::Picker>, ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        legend(ui, files::Mark::On, "Backed up");
        legend(ui, files::Mark::Partial, "Partly");
        legend(ui, files::Mark::Off, "Excluded");
        if ed.kind != Kind::Versioned {
            style::badge(ui, "One folder", Color32::WHITE, ACCENT_BG);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if style::button(ui, icon::REFRESH, "Refresh").clicked() {
                ed.tree.refresh();
            }
            style::switch_row(ui, &mut ed.tree.show_files, icon::FILE, "Show files");
            picker_button(ui, pick, PickTarget::JobSource, "Add a folder");
        });
    });
    if let Some(p) = picker::inline(pick, ui, PickTarget::JobSource) {
        ed.tick(&p, true);
        ed.tree.reveal(&ed.sel);
    }
    ui.add_space(2.0);

    // What is ticked, and what is left out, under the tree.
    let mut actions: Vec<Action> = Vec::new();
    egui::Panel::bottom("selection_summary")
        .resizable(true)
        .default_size(170.0)
        .min_size(90.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("selection_summary_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    if ed.sel.sources.is_empty() {
                        ui.colored_label(
                            style::AMBER,
                            style::label(icon::WARNING, "Nothing ticked yet"),
                        );
                    }
                    for s in &ed.sel.sources {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::CHECK).color(style::GREEN));
                            ui.label(RichText::new(icon::FOLDER).color(ACCENT));
                            ui.label(RichText::new(s).monospace());
                            if style::icon_button(ui, icon::CLOSE, "Untick").clicked() {
                                actions.push(Action::Set(s.clone(), false));
                            }
                        });
                    }
                    for k in &ed.sel.skip {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::BLOCK).color(style::AMBER));
                            ui.label(RichText::new(k).monospace().color(MUTED));
                            if style::icon_button(ui, icon::UNDO, "Back it up again").clicked() {
                                actions.push(Action::Set(k.clone(), true));
                            }
                        });
                    }
                });
        });
    let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let rect = ui.available_rect_before_wrap();
    actions.extend(ed.tree.show(ui, &ed.sel, false));
    for Action::Set(p, on) in actions {
        ed.tick(&p, on);
    }
    if hovering {
        let r = rect.shrink(6.0);
        ui.painter().rect(
            r,
            10,
            ACCENT.gamma_multiply(0.18),
            Stroke::new(2.0, ACCENT),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            style::label(icon::DOWN, "Drop to back up"),
            egui::FontId::new(22.0, style::semibold()),
            Color32::WHITE,
        );
    }
}

/// A tick box drawn as in the tree, with what it means.
fn legend(ui: &mut egui::Ui, m: files::Mark, text: &str) {
    files::mark(ui, m);
    ui.label(RichText::new(text).color(MUTED).size(13.0));
    ui.add_space(6.0);
}

fn picker_button(
    ui: &mut egui::Ui,
    slot: &mut Option<picker::Picker>,
    target: PickTarget,
    text: &str,
) {
    if ui
        .add(egui::Button::new(style::label(icon::ADD, text)))
        .clicked()
    {
        *slot = picker::Picker::native(target, "");
    }
}

/// Validate and save the job in the open editor.
pub fn save_editor(app: &mut App) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let job = ed.build()?;
    let original = ed.saved.as_ref().map(|j| j.name.clone());
    let clash = app
        .cfg
        .jobs
        .iter()
        .any(|j| j.name.eq_ignore_ascii_case(&job.name) && Some(&j.name) != original.as_ref());
    if clash {
        return Err(format!("there is already a job called '{}'", job.name));
    }
    match original.and_then(|o| app.cfg.jobs.iter().position(|j| j.name == o)) {
        Some(i) => app.cfg.jobs[i] = job.clone(),
        None => app.cfg.jobs.push(job.clone()),
    }
    app.store.save(&app.cfg)?;
    let msg = format!("Saved job '{}'", job.name);
    app.toast(msg.clone(), true);
    if let Some(ed) = app.editor.as_mut() {
        ed.saved = Some(job);
        ed.error = None;
    }
    Ok(msg)
}

/// Remove the job open in the editor (not its backups).
pub fn delete_job(app: &mut App) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let name = ed
        .saved
        .as_ref()
        .map(|j| j.name.clone())
        .ok_or("this is a new job; nothing to delete")?;
    app.cfg.jobs.retain(|j| j.name != name);
    app.store.save(&app.cfg)?;
    let msg = format!("Removed job '{name}'");
    app.toast(msg.clone(), true);
    app.editor = None;
    Ok(msg)
}

impl Editor {
    /// Set fields from JSON (the API's `editor_set`). Unknown keys are errors.
    pub fn apply(&mut self, v: &serde_json::Value) -> Result<(), String> {
        let obj = v.as_object().ok_or("expected an object of fields")?;
        let s = |v: &serde_json::Value| -> Result<String, String> {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{v} is not text"))
        };
        let list = |v: &serde_json::Value| -> Result<Vec<String>, String> {
            match v {
                serde_json::Value::Array(a) => a.iter().map(s).collect(),
                serde_json::Value::String(t) if t.is_empty() => Ok(Vec::new()),
                other => Ok(vec![s(other)?]),
            }
        };
        let n = |v: &serde_json::Value| -> Result<u32, String> {
            v.as_u64()
                .map(|x| x as u32)
                .ok_or_else(|| format!("{v} is not a number"))
        };
        let b = |v: &serde_json::Value| -> Result<bool, String> {
            v.as_bool().ok_or_else(|| format!("{v} is not true/false"))
        };
        for (k, v) in obj {
            match k.as_str() {
                "name" => self.name = s(v)?,
                "kind" => {
                    self.kind = Kind::parse(&s(v)?).ok_or("kind is versioned, mirror or sync")?
                }
                "sources" => self.sel = Selection::new(&list(v)?, &self.sel.skip),
                "skip" => self.sel = Selection::new(&self.sel.sources, &list(v)?),
                "skip_types" => {
                    let types: Vec<String> = list(v)?
                        .iter()
                        .flat_map(|t| t.split([' ', ',', ';']).map(str::to_owned).collect::<Vec<_>>())
                        .collect();
                    self.skip = skip::Edit::new(&[], &self.skip.rules(), self.skip.max_size());
                    for t in types {
                        self.skip.add_type(&t);
                    }
                }
                "destination" => self.destination = s(v)?,
                "exclude" => {
                    self.skip =
                        skip::Edit::new(&self.skip.types, &list(v)?, self.skip.max_size())
                }
                "max_size" => {
                    let t = s(v)?;
                    let size = match t.trim() {
                        "" | "none" => None,
                        x => Some(parse_size(x).ok_or_else(|| format!("can't read size '{x}'"))?),
                    };
                    self.skip = skip::Edit::new(&self.skip.types, &self.skip.rules(), size);
                }
                "schedule" => self.sched = schedule::Edit::new(&Schedule::parse(&s(v)?)?),
                "watch" => self.watch = b(v)?,
                "catch_up" => self.catch_up = b(v)?,
                "skip_on_battery" => self.skip_on_battery = b(v)?,
                "shared_skip" => self.shared_skip = b(v)?,
                "section" => {
                    self.section = Section::parse(&s(v)?)
                        .ok_or("section is files, exclusions, schedule, destination or options")?
                }
                "keep_last" => self.retention.last = n(v)?,
                "keep_hourly" => self.retention.hourly = n(v)?,
                "keep_daily" => self.retention.daily = n(v)?,
                "keep_weekly" => self.retention.weekly = n(v)?,
                "keep_monthly" => self.retention.monthly = n(v)?,
                "keep_yearly" => self.retention.yearly = n(v)?,
                "keep_deleted" => self.keep_deleted = b(v)?,
                "test_restore" => self.test_restore = n(v)?,
                "verify" => self.verify = b(v)?,
                "full_verify_days" => self.full_verify_days = n(v)?,
                "vss" => {
                    self.vss = Vss::parse(&s(v)?).ok_or("vss is auto, off or require")?
                }
                "enabled" => self.enabled = b(v)?,
                other => return Err(format!("unknown editor field '{other}'")),
            }
        }
        Ok(())
    }

    /// The fields as the API reports them.
    pub fn state(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "original": self.original_name(),
            "section": self.section.as_str(),
            "dirty": self.dirty(),
            "error": self.error,
            "problem": self.build().err(),
            "sources": self.sel.sources,
            "skip": self.sel.skip,
            "skip_types": self.skip.types,
            "exclude": self.skip.rules(),
            "max_size": self.skip.max_size(),
            "schedule": self.sched.build().ok().map(|s| s.to_string()),
            "schedule_words": self.sched.build().ok().map(|s| s.describe()),
            "watch": self.watch,
            "catch_up": self.catch_up,
            "skip_on_battery": self.skip_on_battery,
            "shared_skip": self.shared_skip,
            "verify": self.verify,
            "full_verify_days": self.full_verify_days,
            "found_types": self.found.as_ref().map(|f| f.len()),
        })
    }

    pub fn set_error(&mut self, e: String) {
        self.error = Some(e);
    }

    /// Name of the job being edited (None for a new job).
    pub fn original_name(&self) -> Option<&str> {
        self.saved.as_ref().map(|j| j.name.as_str())
    }

    /// Open or close a folder in the tree (the API's `tree_open`).
    pub fn tree_open(&mut self, path: &str, open: bool) {
        self.tree.set_open(path, open);
    }

    pub fn set_show_files(&mut self, on: bool) {
        self.tree.show_files = on;
    }
}

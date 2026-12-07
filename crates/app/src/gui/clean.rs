//! Cleanup tab: pick the drives and options, look for junk in the known
//! places, browse every file found and tick down to single files and
//! folders, delete only what is ticked (after asking), then see what became
//! of each file.

use std::collections::{BTreeMap, HashSet};

use btu_clean::{
    FILE_TYPES, Options, Outcome, Preview, Report, apply, check_type_pattern, display, drive_of, known_rules,
    known_rules_with, now_filetime, type_patterns,
};
use btu_scan::drives::DriveKind;
use btu_scan::human_bytes;
use egui::{self, Align2, Color32, FontId, Margin, RichText, Sense, Stroke};

use super::style::{self, ACCENT, AMBER, GREEN, MUTED, RED, icon};
use super::{App, Done, menu};
use crate::settings::{CleanPrefs, Settings};

const TICKS_PER_HOUR: u64 = 36_000_000_000;
const ROW_H: f32 = 22.0;

/// The ages a kind of junk can be kept for, in hours.
const AGES: [(u64, &str); 10] = [
    (0, "Any age"),
    (1, "1 hour"),
    (24, "1 day"),
    (72, "3 days"),
    (168, "1 week"),
    (336, "2 weeks"),
    (720, "30 days"),
    (2160, "90 days"),
    (4320, "180 days"),
    (8760, "1 year"),
];

/// The smallest file to take, in bytes.
const SIZES: [(u64, &str); 7] = [
    (0, "Any size"),
    (1 << 10, "1 KiB"),
    (64 << 10, "64 KiB"),
    (1 << 20, "1 MiB"),
    (10 << 20, "10 MiB"),
    (100 << 20, "100 MiB"),
    (1 << 30, "1 GiB"),
];

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Page {
    #[default]
    Overview,
    Browse,
    Results,
}

impl Page {
    pub fn as_str(self) -> &'static str {
        match self {
            Page::Overview => "overview",
            Page::Browse => "browse",
            Page::Results => "results",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Sort {
    /// Largest first.
    #[default]
    Size,
    /// Oldest first.
    Age,
    /// A to Z.
    Path,
}

/// A kind of junk as the rules describe it, shown before the first look.
pub struct RuleInfo {
    pub id: String,
    pub name: String,
    pub about: String,
    pub min_age_hours: u64,
    pub age_applies: bool,
}

#[derive(Default)]
pub struct View {
    /// Everything the last look found, before the options pick from it.
    pub raw: Option<Preview>,
    /// What the options pick from the look: what is shown and deleted.
    pub preview: Option<Preview>,
    /// The drives the last look was made on, and the ones the running
    /// look is being made on.
    scanned: Vec<char>,
    scanning: Vec<char>,
    /// The file type patterns the last look and the running one took.
    scanned_types: Vec<String>,
    scanning_types: Vec<String>,
    /// Kinds of junk ticked for deletion.
    pub selected: HashSet<String>,
    /// The "are you sure" question is showing.
    pub confirm: bool,
    pub report: Option<Report>,
    /// Kinds whose details (folders, what was left alone) are shown.
    pub open: HashSet<String>,
    pub rules: Vec<RuleInfo>,
    /// The saved options (loaded on first use).
    pub prefs: Option<CleanPrefs>,
    pub page: Page,
    /// Per kind, per file: unticked by hand.
    pub off: Vec<Vec<bool>>,
    /// Per kind, per folder: the whole folder unticked.
    pub off_roots: Vec<Vec<bool>>,
    // The file browser.
    /// One kind, or every kind.
    pub kind: Option<String>,
    pub filter: String,
    pub sort: Sort,
    /// The other way round.
    pub rev: bool,
    rows: Vec<(u32, u32)>,
    rows_key: Option<(Option<String>, String, Sort, bool, u64)>,
    generation: u64,
    // The results.
    /// Only results of this kind (Failed(0) stands for every failure).
    pub outcome: Option<Outcome>,
    pub res_filter: String,
    res_rows: Vec<u32>,
    res_key: Option<(Option<Outcome>, String, u64)>,
    /// The "never delete" field while it is being typed in.
    skip_text: Option<String>,
    /// The "also these types" field while it is being typed in.
    types_text: Option<String>,
}

impl View {
    fn load_rules(&mut self) {
        if self.rules.is_empty() {
            self.rules = known_rules()
                .into_iter()
                .map(|r| RuleInfo {
                    id: r.id,
                    name: r.name,
                    about: r.about,
                    min_age_hours: r.min_age_hours,
                    age_applies: r.age_applies,
                })
                .collect();
        }
    }

    /// A new look: pick from it with `opts`, ticks fresh from the saved ones.
    pub fn set_preview(&mut self, raw: Preview, opts: &Options) {
        self.scanned = std::mem::take(&mut self.scanning);
        self.scanned_types = std::mem::take(&mut self.scanning_types);
        self.raw = Some(raw);
        self.preview = None;
        self.refilter(opts);
        self.confirm = false;
        if self.page == Page::Results {
            self.page = Page::Overview;
        }
    }

    /// Pick from the last look again with changed options (ages, sizes,
    /// names, drives), keeping what was ticked and unticked by hand.
    pub fn refilter(&mut self, opts: &Options) {
        let Some(raw) = &self.raw else {
            return;
        };
        let p = apply(raw, opts);
        let prefs = self.prefs.clone().unwrap_or_default();
        // What was unticked by hand, by path, and which kinds had files.
        let mut off_files: HashSet<&std::path::Path> = HashSet::new();
        let mut off_roots: HashSet<&std::path::Path> = HashSet::new();
        let mut had: HashSet<&str> = HashSet::new();
        if let Some(old) = &self.preview {
            for (gi, g) in old.groups.iter().enumerate() {
                if !g.files.is_empty() {
                    had.insert(&g.id);
                }
                for (fi, it) in g.files.iter().enumerate() {
                    if self.off.get(gi).and_then(|v| v.get(fi)).copied().unwrap_or(false) {
                        off_files.insert(&it.path);
                    }
                }
                for (ri, r) in g.roots.iter().enumerate() {
                    if self.off_roots.get(gi).and_then(|v| v.get(ri)).copied().unwrap_or(false) {
                        off_roots.insert(r);
                    }
                }
            }
        }
        let mut selected = HashSet::new();
        for g in &p.groups {
            // A kind keeps its tick; one that had nothing before starts as
            // saved (some, like the recycle bin, start unticked).
            let on = if had.contains(g.id.as_str()) {
                self.selected.contains(&g.id)
            } else {
                prefs.ticks.get(&g.id).copied().unwrap_or(g.ticked)
            };
            if on && !g.files.is_empty() {
                selected.insert(g.id.clone());
            }
        }
        let off = p
            .groups
            .iter()
            .map(|g| g.files.iter().map(|it| off_files.contains(it.path.as_path())).collect())
            .collect();
        let roots = p
            .groups
            .iter()
            .map(|g| g.roots.iter().map(|r| off_roots.contains(r.as_path())).collect())
            .collect();
        self.selected = selected;
        self.off = off;
        self.off_roots = roots;
        self.generation += 1;
        self.rows_key = None;
        if self.kind.as_ref().is_some_and(|k| !p.groups.iter().any(|g| &g.id == k)) {
            self.kind = None;
        }
        self.preview = Some(p);
    }

    pub fn set_report(&mut self, r: Report) {
        self.report = Some(r);
        self.generation += 1;
        self.res_key = None;
        self.outcome = None;
        self.page = Page::Results;
    }

    /// Is this file ticked (ignoring whether its kind is)?
    fn file_on(&self, gi: usize, fi: usize, root: usize) -> bool {
        !self.off.get(gi).and_then(|v| v.get(fi)).copied().unwrap_or(false)
            && !self.off_roots.get(gi).and_then(|v| v.get(root)).copied().unwrap_or(false)
    }

    /// Tick one file. If its kind or folder wasn't ticked, that gets
    /// ticked with only this file in it, never everything else there too.
    fn tick_file(&mut self, p: &Preview, gi: usize, fi: usize) {
        let (Some(g), Some(off), Some(roots)) = (p.groups.get(gi), self.off.get_mut(gi), self.off_roots.get_mut(gi))
        else {
            return;
        };
        let Some(root) = g.files.get(fi).map(|it| it.root) else {
            return;
        };
        if !self.selected.contains(&g.id) {
            off.iter_mut().for_each(|x| *x = true);
            roots.iter_mut().for_each(|x| *x = false);
            self.selected.insert(g.id.clone());
        } else if roots.get(root).copied().unwrap_or(false) {
            for (x, it) in off.iter_mut().zip(&g.files) {
                if it.root == root {
                    *x = true;
                }
            }
            roots[root] = false;
        }
        off[fi] = false;
    }

    /// Per kind: files and bytes ticked inside it.
    pub fn per_group(&self) -> Vec<(u64, u64)> {
        let Some(p) = &self.preview else {
            return Vec::new();
        };
        p.groups
            .iter()
            .enumerate()
            .map(|(gi, g)| {
                g.files
                    .iter()
                    .enumerate()
                    .filter(|(fi, it)| self.file_on(gi, *fi, it.root))
                    .fold((0, 0), |(n, b), (_, it)| (n + 1, b + it.size))
            })
            .collect()
    }

    /// Files and bytes that would be deleted.
    pub fn chosen(&self) -> (u64, u64) {
        let Some(p) = &self.preview else {
            return (0, 0);
        };
        self.per_group()
            .into_iter()
            .zip(&p.groups)
            .filter(|(_, g)| self.selected.contains(&g.id))
            .fold((0, 0), |(n, b), ((gn, gb), _)| (n + gn, b + gb))
    }

    /// The look with only the ticked files left in, and the kinds to delete.
    fn to_delete(&self) -> Option<(Preview, Vec<String>)> {
        let p = self.preview.as_ref()?;
        let mut out = Preview { groups: Vec::new(), cancelled: p.cancelled, looked_at: p.looked_at };
        for (gi, g) in p.groups.iter().enumerate() {
            if !self.selected.contains(&g.id) {
                continue;
            }
            let mut g = g.clone();
            let mut fi = 0;
            g.files.retain(|it| {
                let on = self.file_on(gi, fi, it.root);
                fi += 1;
                on
            });
            g.dirs.retain(|d| {
                !self.off_roots.get(gi).and_then(|v| v.get(d.root)).copied().unwrap_or(false)
            });
            g.bytes = g.files.iter().map(|i| i.size).sum();
            out.groups.push(g);
        }
        let ids = out.groups.iter().map(|g| g.id.clone()).collect();
        Some((out, ids))
    }
}

/// Drives cleanup can look on: not network or optical ones.
fn cleanable(d: &btu_scan::drives::Drive) -> bool {
    matches!(d.kind, DriveKind::Fixed | DriveKind::Removable | DriveKind::RamDisk)
}

fn letter(d: &btu_scan::drives::Drive) -> Option<char> {
    d.root.chars().next().map(|c| c.to_ascii_uppercase())
}

fn load_prefs(app: &mut App) -> CleanPrefs {
    if app.clean.prefs.is_none() {
        app.clean.prefs = Some(Settings::load(&app.store).clean);
    }
    app.clean.prefs.clone().unwrap_or_default()
}

fn save_prefs(app: &mut App, p: CleanPrefs) {
    let mut s = Settings::load(&app.store);
    s.clean = p.clone();
    if let Err(e) = s.save(&app.store) {
        app.toast(format!("Couldn't save the cleanup options: {e}"), false);
    }
    // The Settings tab keeps its own copy; keep it up to date so saving
    // there doesn't put the old options back.
    if let Some(s) = app.prefs.settings.as_mut() {
        s.clean = p.clone();
    }
    app.clean.prefs = Some(p.clone());
    // Ages, sizes and names pick from the last look: no new look needed.
    let opts = options(app, &p);
    app.clean.refilter(&opts);
}

/// A look finished: show it, picked by the saved options.
pub fn got_preview(app: &mut App, raw: Preview) {
    let prefs = load_prefs(app);
    let opts = options(app, &prefs);
    app.clean.set_preview(raw, &opts);
}

/// The options to look with, from the saved ones.
fn options(app: &App, prefs: &CleanPrefs) -> Options {
    Options {
        drives: app
            .drives
            .iter()
            .filter(|d| cleanable(d))
            .filter_map(letter)
            .filter(|l| !prefs.drives_off.contains(l))
            .collect(),
        min_age: prefs.min_age.iter().map(|(k, v)| (k.clone(), *v)).collect(),
        min_size: prefs.min_size,
        skip: prefs.skip.clone(),
    }
}

pub fn start_scan(app: &mut App, ctx: &egui::Context, drives: Option<Vec<char>>) -> Result<String, String> {
    if app.busy() {
        return Err("something is already running".into());
    }
    let prefs = load_prefs(app);
    let mut opts = options(app, &prefs);
    if let Some(d) = drives {
        opts.drives = d.into_iter().map(|c| c.to_ascii_uppercase()).collect();
    }
    if opts.drives.is_empty() {
        return Err("pick at least one drive to look on".into());
    }
    let types = type_patterns(&prefs.types_off, &prefs.types_extra);
    app.clean.scanning = opts.drives.clone();
    app.clean.scanning_types = types.clone();
    app.clean.report = None;
    app.spawn(ctx, "Looking for junk", None, move |set, cancel| {
        Done::CleanPreview(Box::new(btu_clean::preview_with(
            &known_rules_with(&types),
            &opts,
            &mut |m| set(m),
            cancel,
        )))
    });
    Ok("looking (use wait)".into())
}

pub fn start_delete(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    if app.busy() {
        return Err("something is already running".into());
    }
    let (n, _) = app.clean.chosen();
    if n == 0 {
        return Err("nothing is ticked".into());
    }
    let (preview, ids) = app.clean.to_delete().ok_or("look for junk first")?;
    // Deleting works from this look once; look again afterwards.
    app.clean.preview = None;
    app.clean.raw = None;
    app.clean.confirm = false;
    app.spawn(ctx, format!("Deleting {n} files"), None, move |set, cancel| {
        Done::CleanReport(btu_clean::delete(&preview, &ids, &mut |m| set(m), cancel))
    });
    Ok("deleting (use wait)".into())
}

fn age_words(hours: u64) -> String {
    match AGES.iter().find(|(h, _)| *h == hours) {
        Some((_, w)) => w.to_string(),
        None if hours.is_multiple_of(24) => format!("{} days", hours / 24),
        None => format!("{hours} hours"),
    }
}

/// How long ago a FILETIME stamp was, shortly.
fn ago(now: u64, stamp: u64) -> String {
    let h = now.saturating_sub(stamp) / TICKS_PER_HOUR;
    match h {
        0 => "< 1 h".into(),
        1..=47 => format!("{h} h"),
        48..=1439 => format!("{} d", h / 24),
        1440..=17519 => format!("{} mo", h / 730),
        _ => format!("{} y", h / 8760),
    }
}

fn outcome_color(o: Outcome) -> Color32 {
    match o {
        Outcome::Deleted => GREEN(),
        Outcome::InUse | Outcome::Changed | Outcome::Gone | Outcome::NotEmpty => AMBER(),
        Outcome::Denied | Outcome::Outside | Outcome::Failed(_) => RED(),
    }
}

fn kind_label(o: Outcome) -> String {
    match o {
        Outcome::Failed(_) => "Failed".into(),
        o => o.label(),
    }
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    load_prefs(app);
    app.clean.load_rules();
    let busy = app.busy();
    let has = app.clean.preview.is_some();
    let mut scan = false;
    style::page_header(ui, icon::BROOM, "Cleanup", |ui| {
        if style::primary(ui, !busy, icon::SEARCH, if has { "Look again" } else { "Look for junk" })
            .clicked()
        {
            scan = true;
        }
    });
    if scan && let Err(e) = start_scan(app, ctx, None) {
        app.toast(e, false);
    }

    // Which page: the overview, every file found, what the delete did.
    let found = app.clean.preview.as_ref().map_or(0, |p| p.files());
    let browse = format!("Browse files ({found})");
    let mut pages = vec![(Page::Overview, icon::LIST, "Overview")];
    if has {
        pages.push((Page::Browse, icon::FILE, browse.as_str()));
    }
    if app.clean.report.is_some() {
        pages.push((Page::Results, icon::DONE, "Results"));
    }
    if !pages.iter().any(|(p, _, _)| *p == app.clean.page) {
        app.clean.page = Page::Overview;
    }
    let mut page = app.clean.page;
    style::segmented(ui, &mut page, &pages);
    app.clean.page = page;
    ui.add_space(8.0);

    // The footer: totals and the delete button (asks in place).
    let mut go = false;
    if let Some(p) = &app.clean.preview {
        let (n, bytes) = app.clean.chosen();
        egui::Panel::bottom("clean_footer")
            .frame(egui::Frame::new().inner_margin(Margin::symmetric(4, 8)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} files found", p.files())).family(style::semibold()));
                    ui.label(RichText::new(human_bytes(p.bytes())).color(MUTED()));
                    if p.looked_at > 0 {
                        ui.label(
                            RichText::new(format!("· {} files and folders looked at", p.looked_at)).color(MUTED()),
                        );
                    }
                    if p.cancelled {
                        style::badge(ui, "Cancelled: incomplete", AMBER(), style::SURFACE2());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if app.clean.confirm {
                            if ui.button("Cancel").clicked() {
                                app.clean.confirm = false;
                            }
                            if style::danger(ui, true, icon::DELETE, "Delete").clicked() {
                                go = true;
                            }
                            ui.label(
                                RichText::new(format!(
                                    "Delete {n} files ({})? This can't be undone.",
                                    human_bytes(bytes)
                                ))
                                .strong(),
                            );
                        } else {
                            let b = egui::Button::new(
                                RichText::new(style::label(
                                    icon::DELETE,
                                    &format!("Delete ticked: {n} files, {}", human_bytes(bytes)),
                                ))
                                .color(Color32::WHITE),
                            )
                            .fill(if n > 0 && !busy { RED() } else { style::SURFACE2() });
                            if ui.add_enabled(!busy && n > 0, b).clicked() {
                                app.clean.confirm = true;
                            }
                        }
                    });
                });
            });
    }

    match app.clean.page {
        Page::Overview => overview(app, ui),
        Page::Browse => match app.clean.preview.take() {
            Some(p) => {
                browse_page(&mut app.clean, &p, ui);
                app.clean.preview = Some(p);
            }
            None => {
                ui.label(RichText::new("Look for junk first.").color(MUTED()));
            }
        },
        Page::Results => {
            if let Some(r) = app.clean.report.take() {
                results_page(&mut app.clean, &r, ui);
                app.clean.report = Some(r);
            }
        }
    }
    if go && let Err(e) = start_delete(app, ui.ctx()) {
        app.toast(e, false);
    }
}

// ------------------------------------------------------------- overview

fn overview(app: &mut App, ui: &mut egui::Ui) {
    egui::ScrollArea::vertical()
        .id_salt("clean_overview")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            options_card(app, ui);
            ui.add_space(8.0);
            if let Some(r) = &app.clean.report {
                let mut details = false;
                report_banner(ui, r, Some(&mut details));
                if details {
                    app.clean.page = Page::Results;
                }
                ui.add_space(8.0);
            }
            kinds_table(app, ui);
            if app.clean.preview.is_some() {
                ui.add_space(12.0);
                drive_summary(app, ui);
            }
        });
}

fn report_banner(ui: &mut egui::Ui, r: &Report, details: Option<&mut bool>) {
    let ok = r.failed.is_empty() && r.denied == 0 && r.refused == 0;
    let c = if ok { GREEN() } else { AMBER() };
    egui::Frame::new()
        .fill(c.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0, c.gamma_multiply(0.5)))
        .corner_radius(8)
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(style::label(if ok { icon::DONE } else { icon::WARNING }, &r.summary()))
                        .color(c),
                );
                if let Some(d) = details {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::button(ui, icon::LIST, "See every file").clicked() {
                            *d = true;
                        }
                    });
                }
            });
        });
}

/// Drives, smallest size, names never to delete.
fn options_card(app: &mut App, ui: &mut egui::Ui) {
    let mut prefs = app.clean.prefs.clone().unwrap_or_default();
    let mut changed = false;
    let drives: Vec<(char, String, Option<u64>)> = app
        .drives
        .iter()
        .filter(|d| cleanable(d))
        .filter_map(|d| letter(d).map(|l| (l, d.label.clone(), d.free)))
        .collect();
    let mut rescan_drives = false;
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::SLIDERS, "Where and what");
        ui.horizontal_wrapped(|ui| {
            ui.add_sized([150.0, 26.0], egui::Label::new(RichText::new("Drives to look on").color(MUTED())));
            for (l, label, free) in &drives {
                let on = !prefs.drives_off.contains(l);
                let mut text = if label.is_empty() { format!("{l}:") } else { format!("{l}:  {label}") };
                if let Some(f) = free {
                    text.push_str(&format!("  ·  {} free", human_bytes(*f)));
                }
                if style::chip(ui, &text, on, ACCENT(), false, false).clicked {
                    if on {
                        prefs.drives_off.push(*l);
                    } else {
                        prefs.drives_off.retain(|x| x != l);
                    }
                    changed = true;
                }
            }
            ui.add_space(6.0);
            if ui.small_button("All").clicked() {
                prefs.drives_off.clear();
                changed = true;
            }
            if ui.small_button("None").clicked() {
                prefs.drives_off = drives.iter().map(|(l, _, _)| *l).collect();
                changed = true;
            }
            if style::icon_button(ui, icon::REFRESH, "Look for drives again").clicked() {
                rescan_drives = true;
            }
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_sized([150.0, 22.0], egui::Label::new(RichText::new("Skip files smaller than").color(MUTED())));
            let now = SIZES
                .iter()
                .find(|(b, _)| *b == prefs.min_size)
                .map(|(_, w)| w.to_string())
                .unwrap_or_else(|| human_bytes(prefs.min_size));
            egui::ComboBox::from_id_salt("clean_min_size")
                .width(110.0)
                .selected_text(now)
                .show_ui(ui, |ui| {
                    for (b, w) in SIZES {
                        if ui.selectable_label(prefs.min_size == b, w).clicked() && prefs.min_size != b {
                            prefs.min_size = b;
                            changed = true;
                        }
                    }
                });
            ui.add_space(24.0);
            ui.label(RichText::new("Never delete names like").color(MUTED()));
            let text = app.clean.skip_text.get_or_insert_with(|| prefs.skip.join(", "));
            let r = ui
                .add(egui::TextEdit::singleline(text).desired_width(280.0))
                .on_hover_text("File names to always leave, separated by commas; * and ? match anything (*.iso, setup*.exe)");
            if r.changed() {
                prefs.skip = text
                    .split([',', ';'])
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                changed = true;
            }
            if r.lost_focus() {
                app.clean.skip_text = None;
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.add_sized([150.0, 26.0], egui::Label::new(RichText::new("File types to look for").color(MUTED())))
                .on_hover_text("Looked for everywhere on the drives, Windows, program and app-data folders too (\"Files by type, everywhere\" below)");
            for t in &FILE_TYPES {
                let on = !prefs.types_off.iter().any(|x| x == t.id);
                let text = format!("{}  ({})", t.name, t.patterns[0]);
                let c = style::chip(ui, &text, on, ACCENT(), false, false);
                if let Some(r) = &c.response {
                    r.clone().on_hover_text(t.about);
                }
                if c.clicked {
                    if on {
                        prefs.types_off.push(t.id.to_string());
                    } else {
                        prefs.types_off.retain(|x| x != t.id);
                    }
                    changed = true;
                }
            }
            ui.add_space(6.0);
            if ui.small_button("All").clicked() {
                prefs.types_off.clear();
                changed = true;
            }
            if ui.small_button("None").clicked() {
                prefs.types_off = FILE_TYPES.iter().map(|t| t.id.to_string()).collect();
                changed = true;
            }
        });
        ui.horizontal(|ui| {
            ui.add_sized([150.0, 22.0], egui::Label::new(RichText::new("Also these types").color(MUTED())));
            let text = app.clean.types_text.get_or_insert_with(|| prefs.types_extra.join(", "));
            let r = ui
                .add(egui::TextEdit::singleline(text).desired_width(280.0))
                .on_hover_text("More file types to look for everywhere, separated by commas: an extension or a name pattern (pdb, *.cache, crash*.txt)");
            if r.changed() {
                prefs.types_extra = text
                    .split([',', ';'])
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                changed = true;
            }
            if r.lost_focus() {
                app.clean.types_text = None;
            }
            for e in &prefs.types_extra {
                if let Err(why) = check_type_pattern(e) {
                    ui.label(RichText::new(style::label(icon::WARNING, &why)).color(AMBER()).size(12.5));
                }
            }
        });
        if app.clean.raw.is_some()
            && type_patterns(&prefs.types_off, &prefs.types_extra) != app.clean.scanned_types
        {
            ui.add_space(4.0);
            ui.label(
                RichText::new(style::label(icon::INFO, "The file types changed since the last look: look again to use them"))
                    .color(AMBER())
                    .size(12.5),
            );
        }
        // Ages, sizes and names apply at once; only a drive the last look
        // didn't cover needs a new one.
        let missing: Vec<String> = options(app, &prefs)
            .drives
            .iter()
            .filter(|d| !app.clean.scanned.contains(d))
            .map(|d| format!("{d}:"))
            .collect();
        if app.clean.raw.is_some() && !missing.is_empty() {
            ui.add_space(4.0);
            ui.label(
                RichText::new(style::label(
                    icon::INFO,
                    &format!("The last look didn't cover {}: look again to include it", missing.join(" ")),
                ))
                .color(AMBER())
                .size(12.5),
            );
        }
    });
    if rescan_drives {
        app.drives = btu_scan::drives::list();
    }
    if changed {
        save_prefs(app, prefs);
    }
}

fn kinds_table(app: &mut App, ui: &mut egui::Ui) {
    let w = ui.available_width().min(1400.0);
    let (age_w, bar_w, files_w, size_w, tick_w) = (130.0, 140.0, 90.0, 100.0, 110.0);
    let name_w = (w - age_w - bar_w - files_w - size_w - tick_w - 40.0).max(260.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(30.0);
        style::column_head(ui, name_w, "Kind", false);
        style::column_head(ui, age_w, "Keep newer than", false);
        style::column_head(ui, bar_w, "", false);
        style::column_head(ui, files_w, "Files", true);
        style::column_head(ui, size_w, "Found", true);
        style::column_head(ui, tick_w, "Ticked", true);
    });
    ui.separator();

    let prefs = app.clean.prefs.clone().unwrap_or_default();
    let per_group = app.clean.per_group();
    let biggest = app
        .clean
        .preview
        .as_ref()
        .and_then(|p| p.groups.iter().map(|g| g.bytes).max())
        .unwrap_or(0)
        .max(1);
    let mut toggles: Vec<(String, bool)> = Vec::new();
    let mut root_toggles: Vec<(usize, usize, bool)> = Vec::new();
    let mut expand = None;
    let mut age_change = None;
    let mut browse = None;
    let v = &app.clean;
    for (i, r) in v.rules.iter().enumerate() {
        let found = v
            .preview
            .as_ref()
            .and_then(|p| p.groups.iter().position(|g| g.id == r.id).map(|gi| (gi, &p.groups[gi])));
        let open = v.open.contains(&r.id);
        let has_detail = found.is_some_and(|(_, g)| {
            !g.roots.is_empty() || !g.refused.is_empty() || g.recent > 0 || g.filtered > 0
        });
        ui.horizontal(|ui| {
            ui.set_min_height(28.0);
            ui.spacing_mut().item_spacing.x = 0.0;
            let rect = ui.max_rect();
            if i % 2 == 1 {
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(rect.min, egui::vec2(w, 28.0)),
                    0,
                    style::SURFACE(),
                );
            }
            ui.add_space(6.0);
            let files = found.map_or(0, |(_, g)| g.files.len());
            let mut on = v.selected.contains(&r.id);
            if ui
                .add_enabled(files > 0, egui::Checkbox::without_text(&mut on))
                .on_hover_text("Delete this kind of junk")
                .changed()
            {
                toggles.push((r.id.clone(), on));
            }
            ui.add_space(8.0);
            ui.allocate_ui_with_layout(
                egui::vec2(name_w - 14.0, 28.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(name_w - 14.0);
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let arrow = if !has_detail {
                        ""
                    } else if open {
                        icon::CHEVRON_DOWN
                    } else {
                        icon::CHEVRON_RIGHT
                    };
                    ui.add_sized(
                        [12.0, 18.0],
                        egui::Label::new(RichText::new(arrow).size(10.0).color(MUTED())),
                    );
                    let dim = found.is_some() && files == 0;
                    let name = ui
                        .add(
                            egui::Label::new(
                                RichText::new(&r.name)
                                    .family(style::semibold())
                                    .color(if dim || found.is_none() { MUTED() } else { style::TEXT() }),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_text(&r.about);
                    if name.clicked() && has_detail {
                        expand = Some(r.id.clone());
                    }
                    if let Some((_, g)) = found {
                        if g.recent > 0 {
                            style::badge(
                                ui,
                                &format!("{} too new, kept", g.recent),
                                MUTED(),
                                style::SURFACE2(),
                            );
                        }
                        if g.filtered > 0 {
                            style::badge(ui, &format!("{} left by options", g.filtered), MUTED(), style::SURFACE2());
                        }
                        if g.unreadable > 0 {
                            style::badge(ui, &format!("{} unreadable", g.unreadable), AMBER(), style::SURFACE2());
                        }
                        if !g.refused.is_empty() {
                            style::badge(ui, &format!("{} refused", g.refused.len()), AMBER(), style::SURFACE2())
                                .on_hover_text(g.refused.join("\n"));
                        }
                    }
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(age_w, 28.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(age_w);
                    if r.age_applies {
                        let cur = prefs.min_age.get(&r.id).copied().unwrap_or(r.min_age_hours);
                        egui::ComboBox::from_id_salt(("clean_age", &r.id))
                            .width(age_w - 14.0)
                            .selected_text(age_words(cur))
                            .show_ui(ui, |ui| {
                                for (h, words) in AGES {
                                    let label = if h == r.min_age_hours {
                                        format!("{words} (usual)")
                                    } else {
                                        words.to_string()
                                    };
                                    if ui.selectable_label(cur == h, label).clicked() && cur != h {
                                        age_change = Some((r.id.clone(), h, r.min_age_hours));
                                    }
                                }
                            })
                            .response
                            .on_hover_text("Files younger than this are left alone");
                    } else {
                        ui.label(RichText::new("Any age").color(MUTED()))
                            .on_hover_text("Files here keep their old dates, so age means nothing");
                    }
                },
            );
            let (br, _) = ui.allocate_exact_size(egui::vec2(bar_w, 28.0), Sense::hover());
            let br = br.shrink2(egui::vec2(8.0, 10.0));
            ui.painter().rect_filled(br, 4, style::SURFACE2());
            let bytes = found.map_or(0, |(_, g)| g.bytes);
            if bytes > 0 {
                let mut f = br;
                f.set_width((br.width() * bytes as f32 / biggest as f32).max(3.0));
                ui.painter().rect_filled(f, 4, ACCENT());
            }
            let cell = |ui: &mut egui::Ui, width: f32, text: String, strong: bool, color: Color32| {
                let (cr, _) = ui.allocate_exact_size(egui::vec2(width, 28.0), Sense::hover());
                ui.painter().text(
                    cr.right_center() - egui::vec2(6.0, 0.0),
                    Align2::RIGHT_CENTER,
                    text,
                    if strong { FontId::new(13.0, style::semibold()) } else { FontId::proportional(13.0) },
                    color,
                );
            };
            match found {
                Some((gi, g)) => {
                    cell(ui, files_w, g.files.len().to_string(), false, MUTED());
                    cell(ui, size_w, human_bytes(g.bytes), true, if g.bytes > 0 { style::TEXT() } else { MUTED() });
                    let (tn, tb) = per_group.get(gi).copied().unwrap_or((0, 0));
                    let ticked = v.selected.contains(&g.id);
                    let text = if !ticked || tn == 0 {
                        "–".to_string()
                    } else {
                        human_bytes(tb)
                    };
                    let partial = ticked && tn < g.files.len() as u64;
                    cell(ui, tick_w, text, ticked, if partial { AMBER() } else if ticked { GREEN() } else { MUTED() });
                }
                None => {
                    for width in [files_w, size_w, tick_w] {
                        cell(ui, width, "–".into(), false, MUTED());
                    }
                }
            }
        });
        if open && let Some((gi, g)) = found {
            egui::Frame::new()
                .inner_margin(Margin { left: 50, right: 8, top: 2, bottom: 10 })
                .show(ui, |ui| {
                    ui.label(RichText::new(&r.about).size(12.0).color(MUTED()));
                    ui.add_space(2.0);
                    // Each folder it looked in, with what it found there.
                    let mut per_root = vec![(0u64, 0u64); g.roots.len()];
                    for it in &g.files {
                        if let Some(x) = per_root.get_mut(it.root) {
                            x.0 += 1;
                            x.1 += it.size;
                        }
                    }
                    for (ri, root) in g.roots.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let mut on = !v.off_roots.get(gi).and_then(|x| x.get(ri)).copied().unwrap_or(false);
                            if ui
                                .add(egui::Checkbox::without_text(&mut on))
                                .on_hover_text("Delete what is in this folder")
                                .changed()
                            {
                                root_toggles.push((gi, ri, on));
                            }
                            let (n, b) = per_root[ri];
                            ui.add_sized(
                                [80.0, 18.0],
                                egui::Label::new(RichText::new(human_bytes(b)).size(12.0).color(if on { style::TEXT() } else { MUTED() })),
                            );
                            ui.add_sized(
                                [80.0, 18.0],
                                egui::Label::new(RichText::new(format!("{n} files")).size(12.0).color(MUTED())),
                            );
                            let path = display(root);
                            let l = ui.add(
                                egui::Label::new(RichText::new(&path).size(12.0).color(if on { style::TEXT() } else { MUTED() }))
                                    .truncate()
                                    .sense(Sense::click()),
                            );
                            menu::path_menu(&l, &path, true);
                        });
                    }
                    let note = |ui: &mut egui::Ui, text: String, c: Color32| {
                        ui.label(RichText::new(text).size(12.0).color(c));
                    };
                    if g.recent > 0 {
                        note(
                            ui,
                            format!(
                                "{} files ({}) newer than {} left alone",
                                g.recent,
                                human_bytes(g.recent_bytes),
                                age_words(g.min_age_hours).to_lowercase()
                            ),
                            MUTED(),
                        );
                    }
                    if g.filtered > 0 {
                        note(
                            ui,
                            format!(
                                "{} files ({}) left alone by the options (too small, or a name never to delete)",
                                g.filtered,
                                human_bytes(g.filtered_bytes)
                            ),
                            MUTED(),
                        );
                    }
                    if g.unreadable > 0 {
                        note(ui, format!("{} folders or files couldn't be read", g.unreadable), AMBER());
                    }
                    for e in &g.refused {
                        note(ui, format!("Refused: {e}"), AMBER());
                    }
                    if !g.files.is_empty() {
                        ui.add_space(4.0);
                        if style::button(ui, icon::FILE, &format!("Browse these {} files", g.files.len())).clicked() {
                            browse = Some(g.id.clone());
                        }
                    }
                });
        }
    }

    let mut prefs_changed = None;
    for (id, on) in toggles {
        if on {
            app.clean.selected.insert(id.clone());
        } else {
            app.clean.selected.remove(&id);
        }
        let mut p = prefs_changed.take().unwrap_or_else(|| prefs.clone());
        p.ticks.insert(id, on);
        prefs_changed = Some(p);
    }
    if let Some((id, h, usual)) = age_change {
        let mut p = prefs_changed.take().unwrap_or_else(|| prefs.clone());
        if h == usual {
            p.min_age.remove(&id);
        } else {
            p.min_age.insert(id, h);
        }
        prefs_changed = Some(p);
    }
    if let Some(p) = prefs_changed {
        save_prefs(app, p);
    }
    for (gi, ri, on) in root_toggles {
        if let Some(x) = app.clean.off_roots.get_mut(gi).and_then(|v| v.get_mut(ri)) {
            *x = !on;
        }
    }
    if let Some(id) = expand
        && !app.clean.open.remove(&id)
    {
        app.clean.open.insert(id);
    }
    if let Some(id) = browse {
        app.clean.kind = Some(id);
        app.clean.page = Page::Browse;
    }
}

/// What was found on each drive.
fn drive_summary(app: &App, ui: &mut egui::Ui) {
    let v = &app.clean;
    let Some(p) = &v.preview else {
        return;
    };
    // Drive letter -> files, bytes, ticked bytes.
    let mut per: BTreeMap<char, (u64, u64, u64)> = BTreeMap::new();
    for (gi, g) in p.groups.iter().enumerate() {
        let drives: Vec<char> = g.roots.iter().map(|r| drive_of(r).unwrap_or('?')).collect();
        let ticked = v.selected.contains(&g.id);
        for (fi, it) in g.files.iter().enumerate() {
            let e = per.entry(drives.get(it.root).copied().unwrap_or('?')).or_default();
            e.0 += 1;
            e.1 += it.size;
            if ticked && v.file_on(gi, fi, it.root) {
                e.2 += it.size;
            }
        }
    }
    style::card(ui, |ui| {
        ui.set_width(ui.available_width().min(700.0));
        style::title(ui, icon::DRIVE, "Found on each drive");
        if per.is_empty() {
            ui.label(RichText::new("Nothing found on the drives looked at.").color(MUTED()));
            return;
        }
        egui::Grid::new("clean_drives").num_columns(4).spacing([24.0, 4.0]).show(ui, |ui| {
            for h in ["Drive", "Files", "Found", "Ticked"] {
                ui.label(RichText::new(h).size(11.5).color(MUTED()).family(style::semibold()));
            }
            ui.end_row();
            for (d, (n, b, t)) in per {
                ui.label(RichText::new(format!("{d}:")).family(style::semibold()));
                ui.label(RichText::new(n.to_string()).color(MUTED()));
                ui.label(human_bytes(b));
                ui.label(RichText::new(human_bytes(t)).color(if t > 0 { GREEN() } else { MUTED() }));
                ui.end_row();
            }
        });
    });
}

// --------------------------------------------------------------- browse

fn browse_page(v: &mut View, p: &Preview, ui: &mut egui::Ui) {
    // Controls: which kind, a filter, the order.
    ui.horizontal(|ui| {
        let now = v
            .kind
            .as_ref()
            .and_then(|k| p.groups.iter().find(|g| &g.id == k))
            .map_or_else(|| format!("Every kind ({})", p.files()), |g| format!("{} ({})", g.name, g.files.len()));
        egui::ComboBox::from_id_salt("clean_kind")
            .width(260.0)
            .selected_text(now)
            .show_ui(ui, |ui| {
                if ui.selectable_label(v.kind.is_none(), format!("Every kind ({})", p.files())).clicked() {
                    v.kind = None;
                }
                for g in p.groups.iter().filter(|g| !g.files.is_empty()) {
                    let on = v.kind.as_ref() == Some(&g.id);
                    if ui
                        .selectable_label(on, format!("{} ({}, {})", g.name, g.files.len(), human_bytes(g.bytes)))
                        .clicked()
                    {
                        v.kind = Some(g.id.clone());
                    }
                }
            });
        ui.add_space(12.0);
        ui.label(RichText::new(icon::SEARCH).color(MUTED()));
        ui.add(egui::TextEdit::singleline(&mut v.filter).desired_width(240.0))
            .on_hover_text("Show only paths containing this text");
        ui.add_space(12.0);
        ui.label(RichText::new("Order").color(MUTED()));
        style::segmented(
            ui,
            &mut v.sort,
            &[(Sort::Size, icon::RULER, "Size"), (Sort::Age, icon::CLOCK, "Age"), (Sort::Path, icon::FOLDER, "Path")],
        );
        let (ic, tip) = if v.rev { (icon::UP, "Reversed") } else { (icon::DOWN, "Usual order") };
        if style::icon_button(ui, ic, tip).clicked() {
            v.rev = !v.rev;
        }
    });

    let key = (v.kind.clone(), v.filter.trim().to_lowercase(), v.sort, v.rev, v.generation);
    if v.rows_key.as_ref() != Some(&key) {
        let f = &key.1;
        let mut rows: Vec<(u32, u32)> = Vec::new();
        for (gi, g) in p.groups.iter().enumerate() {
            if key.0.as_ref().is_some_and(|k| k != &g.id) {
                continue;
            }
            for (fi, it) in g.files.iter().enumerate() {
                if f.is_empty() || display(&it.path).to_lowercase().contains(f.as_str()) {
                    rows.push((gi as u32, fi as u32));
                }
            }
        }
        let item = |(gi, fi): &(u32, u32)| &p.groups[*gi as usize].files[*fi as usize];
        match v.sort {
            Sort::Size => rows.sort_by_key(|r| std::cmp::Reverse(item(r).size)),
            Sort::Age => rows.sort_by_key(|r| item(r).stamp),
            Sort::Path => rows.sort_by_cached_key(|r| item(r).path.to_string_lossy().to_lowercase()),
        }
        if v.rev {
            rows.reverse();
        }
        v.rows = rows;
        v.rows_key = Some(key);
    }

    // What is shown and ticked, and ticking it all at once.
    let (mut shown_b, mut on_n, mut on_b) = (0u64, 0u64, 0u64);
    for &(gi, fi) in &v.rows {
        let it = &p.groups[gi as usize].files[fi as usize];
        shown_b += it.size;
        if v.selected.contains(&p.groups[gi as usize].id) && v.file_on(gi as usize, fi as usize, it.root) {
            on_n += 1;
            on_b += it.size;
        }
    }
    let mut tick_all = None;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{} files shown, {}", v.rows.len(), human_bytes(shown_b)))
                .family(style::semibold()),
        );
        ui.label(RichText::new(format!("· {on_n} ticked, {}", human_bytes(on_b))).color(MUTED()));
        ui.add_space(12.0);
        if style::button(ui, icon::CHECK, "Tick all shown").clicked() {
            tick_all = Some(true);
        }
        if style::button(ui, icon::CLOSE, "Untick all shown").clicked() {
            tick_all = Some(false);
        }
    });
    if let Some(on) = tick_all {
        let rows = std::mem::take(&mut v.rows);
        for &(gi, fi) in &rows {
            if on {
                v.tick_file(p, gi as usize, fi as usize);
            } else if let Some(x) = v.off.get_mut(gi as usize).and_then(|o| o.get_mut(fi as usize)) {
                *x = true;
            }
        }
        v.rows = rows;
    }
    ui.add_space(4.0);

    let all = v.kind.is_none();
    let w = ui.available_width();
    let (size_w, age_w, kind_w) = (90.0, 70.0, if all { 190.0 } else { 0.0 });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(30.0);
        style::column_head(ui, size_w, "Size", true);
        style::column_head(ui, age_w, "Age", true);
        if all {
            ui.add_space(10.0);
            style::column_head(ui, kind_w, "Kind", false);
        }
        ui.add_space(10.0);
        style::column_head(ui, (w - 30.0 - size_w - age_w - kind_w - 30.0).max(100.0), "Path", false);
    });
    ui.separator();

    let now = now_filetime();
    let mut toggles: Vec<(usize, usize, bool)> = Vec::new();
    egui::ScrollArea::vertical()
        .id_salt("clean_browse")
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, v.rows.len(), |ui, range| {
            for idx in range {
                let (gi, fi) = (v.rows[idx].0 as usize, v.rows[idx].1 as usize);
                let g = &p.groups[gi];
                let it = &g.files[fi];
                let kind_on = v.selected.contains(&g.id);
                let root_on = !v.off_roots.get(gi).and_then(|o| o.get(it.root)).copied().unwrap_or(false);
                let own_on = !v.off.get(gi).and_then(|o| o.get(fi)).copied().unwrap_or(false);
                let live = kind_on && root_on && own_on;
                ui.horizontal(|ui| {
                    ui.set_height(ROW_H);
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if idx % 2 == 1 {
                        let r = ui.max_rect();
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(r.min, egui::vec2(w, ROW_H)),
                            0,
                            style::SURFACE(),
                        );
                    }
                    ui.add_space(6.0);
                    // Shows whether it will really be deleted; ticking it
                    // ticks its kind and folder too.
                    let mut on = live;
                    let tip = if !kind_on {
                        "Its kind isn't ticked; ticking this file ticks it"
                    } else if !root_on {
                        "Its folder isn't ticked; ticking this file ticks it"
                    } else {
                        "Delete this file"
                    };
                    if ui.add(egui::Checkbox::without_text(&mut on)).on_hover_text(tip).changed() {
                        toggles.push((gi, fi, on));
                    }
                    ui.add_space(4.0);
                    let c = if live { style::TEXT() } else { MUTED() };
                    let cell = |ui: &mut egui::Ui, width: f32, text: String, color: Color32| {
                        let (cr, _) = ui.allocate_exact_size(egui::vec2(width, ROW_H), Sense::hover());
                        ui.painter().text(
                            cr.right_center() - egui::vec2(6.0, 0.0),
                            Align2::RIGHT_CENTER,
                            text,
                            FontId::proportional(12.5),
                            color,
                        );
                    };
                    cell(ui, size_w, human_bytes(it.size), c);
                    cell(ui, age_w, ago(now, it.stamp), MUTED());
                    if all {
                        ui.add_space(10.0);
                        let (kr, _) = ui.allocate_exact_size(egui::vec2(kind_w, ROW_H), Sense::hover());
                        ui.painter().with_clip_rect(kr).text(
                            kr.left_center(),
                            Align2::LEFT_CENTER,
                            &g.name,
                            FontId::proportional(12.5),
                            MUTED(),
                        );
                    }
                    ui.add_space(10.0);
                    let path = display(&it.path);
                    let mut text = RichText::new(&path).size(12.5).color(c);
                    if !live {
                        text = text.strikethrough();
                    }
                    let l = ui
                        .add(
                            egui::Label::new(text)
                            .truncate()
                            .sense(Sense::click()),
                        )
                        .on_hover_text(&path);
                    menu::file_menu(&l, &path);
                });
            }
        });
    for (gi, fi, on) in toggles {
        if on {
            v.tick_file(p, gi, fi);
        } else if let Some(x) = v.off.get_mut(gi).and_then(|o| o.get_mut(fi)) {
            *x = true;
        }
    }
}

// -------------------------------------------------------------- results

fn results_page(v: &mut View, r: &Report, ui: &mut egui::Ui) {
    report_banner(ui, r, None);
    ui.add_space(8.0);

    // Per kind: what was deleted, what was left alone.
    let mut left: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    let mut counts: BTreeMap<String, (Outcome, u64, u64)> = BTreeMap::new();
    for e in &r.entries {
        if e.outcome != Outcome::Deleted {
            let x = left.entry(e.group.as_str()).or_default();
            x.0 += 1;
            x.1 += e.size;
        }
        let k = e.outcome.kind();
        let x = counts.entry(kind_label(k)).or_insert((k, 0, 0));
        x.1 += 1;
        x.2 += e.size;
    }
    let name_of = |id: &str| {
        v.rules.iter().find(|r| r.id == id).map_or_else(|| id.to_string(), |r| r.name.clone())
    };
    style::card(ui, |ui| {
        ui.set_width(ui.available_width().min(820.0));
        style::title(ui, icon::LIST, "Each kind");
        egui::Grid::new("clean_results_kinds").num_columns(5).spacing([24.0, 4.0]).show(ui, |ui| {
            for h in ["Kind", "Deleted", "Freed", "Left alone", ""] {
                ui.label(RichText::new(h).size(11.5).color(MUTED()).family(style::semibold()));
            }
            ui.end_row();
            for (id, n, bytes) in &r.per_rule {
                let (ln, lb) = left.get(id.as_str()).copied().unwrap_or((0, 0));
                ui.label(RichText::new(name_of(id)).family(style::semibold()));
                ui.label(n.to_string());
                ui.label(RichText::new(human_bytes(*bytes)).color(if *bytes > 0 { GREEN() } else { MUTED() }));
                ui.label(RichText::new(ln.to_string()).color(if ln > 0 { AMBER() } else { MUTED() }));
                ui.label(RichText::new(if ln > 0 { human_bytes(lb) } else { String::new() }).color(MUTED()));
                ui.end_row();
            }
        });
        if r.dirs > 0 {
            ui.label(RichText::new(format!("{} emptied folders removed too", r.dirs)).size(12.0).color(MUTED()));
        }
    });
    ui.add_space(8.0);

    // Filter by what happened, and by path.
    ui.horizontal_wrapped(|ui| {
        if style::chip(ui, &format!("Everything ({})", r.entries.len()), v.outcome.is_none(), ACCENT(), false, false)
            .clicked
        {
            v.outcome = None;
        }
        let mut kinds: Vec<&(Outcome, u64, u64)> = counts.values().collect();
        kinds.sort_by_key(|(o, _, _)| *o != Outcome::Deleted);
        for (o, n, b) in kinds {
            let text = format!("{} ({n}, {})", kind_label(*o), human_bytes(*b));
            if style::chip(ui, &text, v.outcome == Some(*o), outcome_color(*o), false, false).clicked {
                v.outcome = Some(*o);
            }
        }
        ui.add_space(12.0);
        ui.label(RichText::new(icon::SEARCH).color(MUTED()));
        ui.add(egui::TextEdit::singleline(&mut v.res_filter).desired_width(240.0))
            .on_hover_text("Show only paths containing this text");
    });
    let key = (v.outcome, v.res_filter.trim().to_lowercase(), v.generation);
    if v.res_key.as_ref() != Some(&key) {
        let f = &key.1;
        v.res_rows = r
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| key.0.is_none_or(|o| e.outcome.kind() == o))
            .filter(|(_, e)| f.is_empty() || display(&e.path).to_lowercase().contains(f.as_str()))
            .map(|(i, _)| i as u32)
            .collect();
        // Problems first, then the biggest.
        v.res_rows.sort_by_key(|&i| {
            let e = &r.entries[i as usize];
            (e.outcome == Outcome::Deleted, std::cmp::Reverse(e.size))
        });
        v.res_key = Some(key);
    }
    ui.add_space(6.0);
    let w = ui.available_width();
    let (what_w, size_w, kind_w) = (200.0, 90.0, 190.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(6.0);
        style::column_head(ui, what_w, "What happened", false);
        style::column_head(ui, size_w, "Size", true);
        ui.add_space(10.0);
        style::column_head(ui, kind_w, "Kind", false);
        style::column_head(ui, (w - what_w - size_w - kind_w - 30.0).max(100.0), "Path", false);
    });
    ui.separator();
    if r.entries.is_empty() {
        ui.label(RichText::new("No files were dealt with.").color(MUTED()));
    }
    egui::ScrollArea::vertical()
        .id_salt("clean_results")
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, v.res_rows.len(), |ui, range| {
            for idx in range {
                let e = &r.entries[v.res_rows[idx] as usize];
                ui.horizontal(|ui| {
                    ui.set_height(ROW_H);
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if idx % 2 == 1 {
                        let rr = ui.max_rect();
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(rr.min, egui::vec2(w, ROW_H)),
                            0,
                            style::SURFACE(),
                        );
                    }
                    ui.add_space(6.0);
                    let (wr, _) = ui.allocate_exact_size(egui::vec2(what_w, ROW_H), Sense::hover());
                    let c = outcome_color(e.outcome);
                    ui.painter().circle_filled(wr.left_center() + egui::vec2(5.0, 0.0), 4.0, c);
                    ui.painter().with_clip_rect(wr).text(
                        wr.left_center() + egui::vec2(16.0, 0.0),
                        Align2::LEFT_CENTER,
                        e.outcome.label(),
                        FontId::proportional(12.5),
                        c,
                    );
                    let (sr, _) = ui.allocate_exact_size(egui::vec2(size_w, ROW_H), Sense::hover());
                    ui.painter().text(
                        sr.right_center() - egui::vec2(6.0, 0.0),
                        Align2::RIGHT_CENTER,
                        human_bytes(e.size),
                        FontId::proportional(12.5),
                        MUTED(),
                    );
                    ui.add_space(10.0);
                    let (kr, _) = ui.allocate_exact_size(egui::vec2(kind_w, ROW_H), Sense::hover());
                    ui.painter().with_clip_rect(kr).text(
                        kr.left_center(),
                        Align2::LEFT_CENTER,
                        name_of(&e.group),
                        FontId::proportional(12.5),
                        MUTED(),
                    );
                    let path = display(&e.path);
                    let l = ui
                        .add(
                            egui::Label::new(RichText::new(&path).size(12.5))
                                .truncate()
                                .sense(Sense::click()),
                        )
                        .on_hover_text(&path);
                    menu::file_menu(&l, &path);
                });
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use btu_clean::{Group, Item};
    use std::path::PathBuf;

    fn group(id: &str, roots: usize, files: &[(usize, u64)]) -> Group {
        Group {
            id: id.into(),
            name: id.into(),
            about: String::new(),
            min_age_hours: 0,
            usual_age_hours: 0,
            age_applies: true,
            ticked: true,
            roots: (0..roots).map(|i| PathBuf::from(format!(r"C:\junk\{id}{i}"))).collect(),
            files: files
                .iter()
                .enumerate()
                .map(|(i, &(root, size))| Item {
                    path: PathBuf::from(format!(r"C:\junk\{id}{root}\f{i}")),
                    size,
                    mtime: 0,
                    stamp: 0,
                    root,
                })
                .collect(),
            dirs: Vec::new(),
            bytes: files.iter().map(|f| f.1).sum(),
            recent: 0,
            recent_bytes: 0,
            filtered: 0,
            filtered_bytes: 0,
            unreadable: 0,
            refused: Vec::new(),
        }
    }

    #[test]
    fn ticking_one_file_never_ticks_its_neighbours() {
        let mut bin = group("recycle-bin", 1, &[(0, 100), (0, 200)]);
        bin.ticked = false;
        let p = Preview {
            groups: vec![group("temp", 2, &[(0, 10), (0, 20), (1, 40)]), bin],
            cancelled: false,
            looked_at: 0,
        };
        let mut v = View::default();
        v.set_preview(p.clone(), &Options::default());
        // Everything but the recycle bin is ticked to begin with.
        assert_eq!(v.chosen(), (3, 70));

        // One file from the unticked recycle bin: only that one.
        v.tick_file(&p, 1, 1);
        assert_eq!(v.chosen(), (4, 270));

        // A whole folder off, then one file in it back on.
        v.off_roots[0][0] = true;
        assert_eq!(v.chosen(), (2, 240));
        v.tick_file(&p, 0, 1);
        assert_eq!(v.chosen(), (3, 260));

        // What gets deleted is exactly what is ticked.
        let (d, ids) = v.to_delete().unwrap();
        assert_eq!(ids, ["temp", "recycle-bin"]);
        let names: Vec<String> = d
            .groups
            .iter()
            .flat_map(|g| g.files.iter().map(|f| display(&f.path)))
            .collect();
        assert_eq!(names, [r"C:\junk\temp0\f1", r"C:\junk\temp1\f2", r"C:\junk\recycle-bin0\f1"]);
        assert_eq!(d.groups[0].bytes, 60);
    }
}

#[cfg(test)]
mod refilter_tests {
    use super::*;
    use btu_clean::{Group, Item};
    use std::path::PathBuf;

    #[test]
    fn changing_the_age_keeps_hand_ticks_and_needs_no_new_look() {
        let now = now_filetime();
        let hour = TICKS_PER_HOUR;
        let files: Vec<Item> = [(1u64, 10u64), (5, 20), (50, 40)]
            .iter()
            .enumerate()
            .map(|(i, &(hours_old, size))| Item {
                path: PathBuf::from(format!(r"C:\junk\f{i}")),
                size,
                mtime: 0,
                stamp: now - hours_old * hour,
                root: 0,
            })
            .collect();
        let g = Group {
            id: "t".into(),
            name: "t".into(),
            about: String::new(),
            min_age_hours: 0,
            usual_age_hours: 0,
            age_applies: true,
            ticked: true,
            roots: vec![PathBuf::from(r"C:\junk")],
            bytes: 70,
            files,
            dirs: Vec::new(),
            recent: 0,
            recent_bytes: 0,
            filtered: 0,
            filtered_bytes: 0,
            unreadable: 0,
            refused: Vec::new(),
        };
        let raw = Preview { groups: vec![g], cancelled: false, looked_at: 3 };
        let mut v = View::default();
        v.set_preview(raw, &Options::default());
        assert_eq!(v.chosen(), (3, 70));
        // Untick the oldest by hand.
        v.off[0][2] = true;
        assert_eq!(v.chosen(), (2, 30));

        // Keep a day: only the 50-hour-old file is old enough, and it stays
        // unticked.
        let mut o = Options::default();
        o.min_age.insert("t".into(), 24);
        v.refilter(&o);
        let p = v.preview.as_ref().unwrap();
        assert_eq!((p.groups[0].files.len(), p.groups[0].recent), (1, 2));
        assert_eq!(v.chosen(), (0, 0));

        // Back to two hours: the other two come back ticked.
        o.min_age.insert("t".into(), 2);
        v.refilter(&o);
        assert_eq!(v.chosen(), (1, 20));
        o.min_age.clear();
        v.refilter(&o);
        assert_eq!(v.chosen(), (2, 30));
    }
}

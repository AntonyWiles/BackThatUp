//! The pane right of the "what to back up" tree: the files in the folder
//! picked in the tree, with their size, type, dates and whether they are
//! backed up, and the properties of the one clicked.

use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use btu_jobs::selection::norm;
use btu_scan::human_bytes;
use egui::{self, Color32, RichText, Sense};

use super::files::{self, Action, Mark};
use super::style::{self, ACCENT, ACCENT_BG, AMBER, MUTED, icon};

const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;
const READONLY: u32 = 0x1;
const ARCHIVE: u32 = 0x20;
const COMPRESSED: u32 = 0x800;
const ENCRYPTED: u32 = 0x4000;
const OFFLINE: u32 = 0x1000;
const LINK: u32 = 0x400;

/// Whether something is backed up, for the pane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    In,
    Partly,
    /// Unticked in the tree.
    Unticked,
    /// Ticked, but a rule (type, pattern, size) leaves it out.
    Rule,
    /// New in a folder that takes no new files or folders.
    New,
    /// Not inside anything the job backs up.
    Outside,
}

impl Status {
    pub fn word(self) -> &'static str {
        match self {
            Status::In => "Backed up",
            Status::Partly => "Partly backed up",
            Status::Unticked => "Excluded",
            Status::Rule => "Left out by a rule",
            Status::New => "New, not taken",
            Status::Outside => "Not backed up",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Status::In => style::GREEN(),
            Status::Partly => AMBER(),
            _ => MUTED(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub full: String,
    pub dir: bool,
    pub size: u64,
    pub modified: u64,
    pub created: u64,
    pub accessed: u64,
    pub attrs: u32,
}

impl Entry {
    /// "Text document" style type, from the extension.
    pub fn type_name(&self) -> String {
        if self.dir {
            return "Folder".into();
        }
        match self.name.rfind('.') {
            Some(i) if i > 0 => format!("{} file", self.name[i + 1..].to_uppercase()),
            _ => "File".into(),
        }
    }

    pub fn attr_words(&self) -> Vec<&'static str> {
        [
            (READONLY, "Read-only"),
            (HIDDEN, "Hidden"),
            (SYSTEM, "System"),
            (ARCHIVE, "Archive"),
            (COMPRESSED, "Compressed"),
            (ENCRYPTED, "Encrypted"),
            (OFFLINE, "Offline (cloud)"),
            (LINK, "Link"),
        ]
        .into_iter()
        .filter(|(b, _)| self.attrs & b != 0)
        .map(|(_, w)| w)
        .collect()
    }
}

/// Windows file time (100 ns since 1601) to Unix seconds.
fn unix(ft: u64) -> u64 {
    (ft / 10_000_000).saturating_sub(11_644_473_600)
}

pub fn list(dir: &str) -> Result<Vec<Entry>, String> {
    if btu_jobs::vdisk::is_virtual(dir) {
        let base = dir.trim_end_matches('\\');
        return Ok(btu_jobs::vdisk::list(dir)?
            .into_iter()
            .map(|e| Entry {
                full: norm(&format!("{base}\\{}", e.name)),
                name: e.name,
                dir: e.dir,
                size: e.size,
                modified: e.modified.max(0) as u64,
                created: 0,
                accessed: 0,
                attrs: if e.hidden { HIDDEN } else { 0 } | if e.system { SYSTEM } else { 0 },
            })
            .collect());
    }
    let rd = std::fs::read_dir(btu_shell::disk_path(dir)).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let full = norm(&Path::new(dir).join(&name).to_string_lossy());
        let Ok(m) = e.metadata() else { continue };
        // A virtual disk opens like a folder (its partitions).
        let disk = !m.is_dir() && btu_vdisk::is_disk_file(Path::new(&name));
        out.push(Entry {
            name,
            full,
            dir: m.is_dir() || disk,
            size: if m.is_dir() { 0 } else { m.len() },
            modified: unix(m.last_write_time()),
            created: unix(m.creation_time()),
            accessed: unix(m.last_access_time()),
            attrs: m.file_attributes(),
        });
    }
    Ok(out)
}

/// Where an item is, when the pane compares the source with the
/// destination (mirror, update and sync jobs).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    /// No comparing: just the source.
    Source,
    /// On both sides; whether they differ (size or modified time).
    Both(bool),
    OnlyLeft,
    OnlyRight,
    /// Named by the job (left out by hand) but on neither side.
    Missing,
}

impl Side {
    pub fn word(self) -> &'static str {
        match self {
            Side::Source => "",
            Side::Both(false) => "On both",
            Side::Both(true) => "On both, different",
            Side::OnlyLeft => "Only in the source",
            Side::OnlyRight => "Only in the destination",
            Side::Missing => "On neither side",
        }
    }

    fn one_side(self) -> bool {
        matches!(self, Side::OnlyLeft | Side::OnlyRight | Side::Missing)
    }
}

/// What the pane shows when it compares both sides.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Filters {
    pub files: bool,
    pub only_left: bool,
    pub only_right: bool,
    pub both: bool,
    pub missing: bool,
}

impl Default for Filters {
    fn default() -> Self {
        Filters { files: true, only_left: true, only_right: true, both: true, missing: true }
    }
}

impl Filters {
    fn shows(&self, e: &Entry, side: Side) -> bool {
        (self.files || e.dir)
            && match side {
                Side::Source => true,
                Side::Both(_) => self.both,
                Side::OnlyLeft => self.only_left,
                Side::OnlyRight => self.only_right,
                Side::Missing => self.missing,
            }
    }
}

/// A change to a folder's "include new files / new folders" switches:
/// the folder, new files taken, new folders taken.
pub struct NewAct(pub String, pub bool, pub bool);

/// What the editor tells the pane each frame.
pub struct Ctx<'a> {
    /// Whether an item is backed up.
    pub status: &'a dyn Fn(&str, bool, u64) -> Status,
    /// For a folder: whether new files and new folders are taken there, and
    /// whether that is its own rule (else: from a folder above). None: the
    /// job can't have such rules.
    pub new_state: Option<&'a dyn Fn(&str) -> (bool, bool, bool)>,
    /// Paths the job names (its sources and what it leaves out), shown when
    /// they are on neither side.
    pub named: &'a [String],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sort {
    Name,
    Size,
    Type,
    Modified,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Details,
    Compact,
}

pub struct Details {
    /// The folder shown.
    pub folder: Option<String>,
    /// The entry clicked, whose properties are shown.
    pub picked: Option<String>,
    pub sort: Sort,
    pub descending: bool,
    pub view: View,
    pub show_hidden: bool,
    pub only_backed_up: bool,
    pub filter: String,
    listing: Option<(String, Result<Vec<Entry>, String>, Instant)>,
    /// Mirror, update and sync: (source folder, destination folder), to
    /// show both sides. Set by the editor each frame.
    pub compare: Option<(String, String)>,
    pub filters: Filters,
    /// The matching folder on the destination, as last read.
    other: Option<(String, Result<Vec<Entry>, String>, Instant)>,
}

impl Default for Details {
    fn default() -> Self {
        Details {
            folder: None,
            picked: None,
            sort: Sort::Name,
            descending: false,
            view: View::Details,
            show_hidden: false,
            only_backed_up: false,
            filter: String::new(),
            listing: None,
            compare: None,
            filters: Filters::default(),
            other: None,
        }
    }
}

/// A file's size, a folder's from Everything or once it has been scanned.
fn shown_size(e: &Entry) -> Option<u64> {
    if e.dir { super::sizes::bytes(&e.full) } else { Some(e.size) }
}

/// Folders first, then by the chosen column.
#[cfg(test)]
pub fn sort(v: &mut [Entry], by: Sort, descending: bool) {
    v.sort_by(|a, b| order(a, b, by, descending));
}

fn order(a: &Entry, b: &Entry, by: Sort, descending: bool) -> std::cmp::Ordering {
    let o = match by {
        Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        Sort::Size => shown_size(a).cmp(&shown_size(b)),
        Sort::Type => a.type_name().cmp(&b.type_name()),
        Sort::Modified => a.modified.cmp(&b.modified),
    };
    let o = if descending { o.reverse() } else { o };
    b.dir.cmp(&a.dir).then(o)
}

impl Details {
    pub fn refresh(&mut self) {
        self.listing = None;
        self.other = None;
    }

    /// The folder on the destination that matches the one shown, when
    /// both sides are compared.
    pub fn other_folder(&self) -> Option<String> {
        let folder = self.folder.as_ref()?;
        let (src, dst) = self.compare.as_ref()?;
        let rel = btu_jobs::selection::rel_within(src, folder)?;
        let mut p = std::path::PathBuf::from(dst);
        for part in rel.split('/').filter(|x| !x.is_empty()) {
            p.push(part);
        }
        Some(norm(&p.to_string_lossy()))
    }

    /// The entries shown, filtered and sorted, with their status and side.
    pub fn entries(&mut self, ctx: &Ctx) -> Vec<(Entry, Status, Side)> {
        let Some(folder) = self.folder.clone() else {
            return Vec::new();
        };
        let fresh = |l: &Option<(String, Result<Vec<Entry>, String>, Instant)>, f: &str| match l {
            Some((p, _, at)) => p == f && at.elapsed() <= Duration::from_secs(5),
            None => false,
        };
        if !fresh(&self.listing, &folder) {
            self.listing = Some((folder.clone(), list(&folder), Instant::now()));
        }
        let other = self.other_folder();
        if let Some(o) = &other
            && !fresh(&self.other, o)
        {
            self.other = Some((o.clone(), list(o), Instant::now()));
        }
        let left: &[Entry] = match &self.listing {
            Some((_, Ok(all), _)) => all,
            _ if other.is_some() => &[],
            _ => return Vec::new(),
        };
        let right: Option<&[Entry]> = match (&other, &self.other) {
            (Some(_), Some((_, Ok(r), _))) => Some(r),
            (Some(_), _) => Some(&[]),
            _ => None,
        };
        let mut v: Vec<(Entry, Side)> = Vec::new();
        match right {
            None => v.extend(left.iter().cloned().map(|e| (e, Side::Source))),
            Some(right) => {
                for e in left {
                    let side = match right.iter().find(|r| r.name.eq_ignore_ascii_case(&e.name)) {
                        Some(r) => Side::Both(
                            !e.dir && (r.size != e.size || r.modified.abs_diff(e.modified) > 2),
                        ),
                        None => Side::OnlyLeft,
                    };
                    v.push((e.clone(), side));
                }
                for r in right {
                    if !left.iter().any(|e| e.name.eq_ignore_ascii_case(&r.name)) {
                        // Shown at the path it would have in the source.
                        let full = norm(&Path::new(&folder).join(&r.name).to_string_lossy());
                        v.push((Entry { full, ..r.clone() }, Side::OnlyRight));
                    }
                }
                for n in ctx.named {
                    let p = Path::new(n);
                    let here = p.parent().is_some_and(|d| norm(&d.to_string_lossy()).eq_ignore_ascii_case(&folder));
                    let name = p.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
                    if here && !name.is_empty() && !v.iter().any(|(e, _)| e.name.eq_ignore_ascii_case(&name)) {
                        let e = Entry {
                            name,
                            full: norm(n),
                            dir: false,
                            size: 0,
                            modified: 0,
                            created: 0,
                            accessed: 0,
                            attrs: 0,
                        };
                        v.push((e, Side::Missing));
                    }
                }
            }
        }
        let f = self.filter.trim().to_lowercase();
        let mut v: Vec<(Entry, Side)> = v
            .into_iter()
            .filter(|(e, _)| self.show_hidden || e.attrs & (HIDDEN | SYSTEM) == 0)
            .filter(|(e, _)| f.is_empty() || e.name.to_lowercase().contains(&f))
            .filter(|(e, side)| self.filters.shows(e, *side))
            .collect();
        let (by, desc) = (self.sort, self.descending);
        v.sort_by(|a, b| order(&a.0, &b.0, by, desc));
        v.into_iter()
            .map(|(e, side)| {
                let s = if matches!(side, Side::OnlyRight | Side::Missing) {
                    Status::Outside
                } else {
                    (ctx.status)(&e.full, e.dir, e.size)
                };
                (e, s, side)
            })
            .filter(|(_, s, _)| !self.only_backed_up || matches!(s, Status::In | Status::Partly))
            .collect()
    }

    /// Draw the pane. Returns tick changes, a folder to open in the tree,
    /// and changes to folders' new-item switches.
    pub fn show(&mut self, ui: &mut egui::Ui, ctx: &Ctx) -> (Vec<Action>, Option<String>, Vec<NewAct>) {
        let mut actions = Vec::new();
        let mut news = Vec::new();
        let mut open: Option<String> = None;
        ui.add_space(4.0);
        let Some(folder) = self.folder.clone() else {
            ui.add_space(20.0);
            return (actions, None, news);
        };
        // Path and going up.
        ui.horizontal(|ui| {
            let parent = Path::new(&folder).parent().map(|p| norm(&p.to_string_lossy()));
            if ui
                .add_enabled(parent.is_some(), egui::Button::new(icon::UP))
                .on_hover_text("Up one folder")
                .clicked()
                && let Some(p) = parent
            {
                open = Some(p);
            }
            ui.label(RichText::new(icon::OPEN_FOLDER).color(AMBER()));
            ui.add(egui::Label::new(RichText::new(&folder).strong()).truncate());
        });
        // View options.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(RichText::new(icon::SEARCH).color(MUTED()));
            ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .desired_width(140.0),
            );
            for (v, text) in [(View::Details, "Details"), (View::Compact, "Compact")] {
                if ui.add(egui::Button::new(text).selected(self.view == v)).clicked() {
                    self.view = v;
                }
            }
            if ui
                .add(egui::Button::new("Hidden files").selected(self.show_hidden))
                .on_hover_text("Show hidden and system files")
                .clicked()
            {
                self.show_hidden = !self.show_hidden;
            }
            if ui
                .add(egui::Button::new("Only backed up").selected(self.only_backed_up))
                .clicked()
            {
                self.only_backed_up = !self.only_backed_up;
            }
            if self.compare.is_some() {
                ui.menu_button(style::label(icon::EYE, "Show"), |ui| {
                    let f = &mut self.filters;
                    ui.checkbox(&mut f.files, "Files");
                    ui.checkbox(&mut f.only_left, "Only in the source");
                    ui.checkbox(&mut f.only_right, "Only in the destination");
                    ui.checkbox(&mut f.both, "On both sides");
                    ui.checkbox(&mut f.missing, "Named by the job, on neither side");
                });
            }
            if style::icon_button(ui, icon::REFRESH, "Read the folder again").clicked() {
                self.refresh();
            }
        });
        // This folder's new-item switches.
        if let Some(state) = ctx.new_state {
            let (mut files, mut folders, own) = state(&folder);
            ui.horizontal(|ui| {
                ui.label(RichText::new("In this folder, take new").color(MUTED()));
                let a = ui.checkbox(&mut files, "files").on_hover_text(
                    "Off: only the files here now (and ones you tick) are taken; new ones are left out",
                );
                let b = ui.checkbox(&mut folders, "folders").on_hover_text(
                    "Off: only the folders here now (and ones you tick) are taken; new ones are left out",
                );
                if a.changed() || b.changed() {
                    news.push(NewAct(folder.clone(), files, folders));
                }
                if !own && !(files && folders) {
                    ui.label(RichText::new("(set on a folder above)").size(11.0).color(MUTED()));
                }
            });
        }
        let rows = self.entries(ctx);
        if let Some((_, Err(e), _)) = &self.listing
            && self.compare.is_none()
        {
            ui.colored_label(style::RED(), format!("Can't open this folder: {e}"));
        }
        if let Some(o) = self.other_folder() {
            let missing = matches!(&self.other, Some((_, Err(_), _)));
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::SYNC).color(MUTED()));
                ui.add(
                    egui::Label::new(
                        RichText::new(if missing {
                            format!("Compared with {o} (not there yet)")
                        } else {
                            format!("Compared with {o}")
                        })
                        .size(11.5)
                        .color(MUTED()),
                    )
                    .truncate(),
                );
            });
        }
        let (files_n, bytes): (usize, u64) = rows
            .iter()
            .filter(|(e, _, side)| !e.dir && !matches!(side, Side::OnlyRight | Side::Missing))
            .fold((0, 0), |(n, b), (e, _, _)| (n + 1, b + e.size));
        let in_bytes: u64 = rows
            .iter()
            .filter(|(e, s, _)| !e.dir && *s == Status::In)
            .map(|(e, _, _)| e.size)
            .sum();
        ui.label(
            RichText::new(format!(
                "{} folders, {files_n} files, {} ({} backed up)",
                rows.iter().filter(|(e, _, _)| e.dir).count(),
                human_bytes(bytes),
                human_bytes(in_bytes)
            ))
            .size(11.5)
            .color(MUTED()),
        );

        // Properties of the clicked entry, at the bottom.
        let picked = self
            .picked
            .as_ref()
            .and_then(|p| rows.iter().find(|(e, _, _)| &e.full == p))
            .map(|(e, s, _)| (e.clone(), *s));
        if let Some((e, s)) = &picked {
            egui::Panel::bottom("file_props")
                .resizable(false)
                .show(ui, |ui| properties(ui, e, *s));
        }

        // Column header.
        let w = ui.available_width();
        let details = self.view == View::Details;
        let cols: &[(Sort, &str, f32)] = if details {
            &[
                (Sort::Name, "Name", 0.0),
                (Sort::Size, "Size", 80.0),
                (Sort::Type, "Type", 90.0),
                (Sort::Modified, "Modified", 125.0),
            ]
        } else {
            &[(Sort::Name, "Name", 0.0), (Sort::Size, "Size", 80.0)]
        };
        let comparing = self.compare.is_some();
        let new_cols = ctx.new_state.is_some();
        let (where_w, new_w) = (150.0, 64.0);
        // Tick box, icon, the Backup column and the gaps between cells.
        let fixed: f32 = cols.iter().map(|c| c.2).sum::<f32>()
            + 200.0
            + if comparing { where_w + 6.0 } else { 0.0 }
            + if new_cols { 2.0 * (new_w + 6.0) } else { 0.0 };
        let name_w = (w - fixed).max(120.0);
        ui.horizontal(|ui| {
            ui.add_space(40.0);
            for (s, text, cw) in cols {
                let cw = if *cw == 0.0 { name_w } else { *cw };
                let arrow = if self.sort == *s {
                    if self.descending { " \u{25BC}" } else { " \u{25B2}" }
                } else {
                    ""
                };
                let r = cell(
                    ui,
                    cw,
                    18.0,
                    egui::Label::new(RichText::new(format!("{text}{arrow}")).strong().size(11.5))
                        .sense(Sense::click()),
                );
                if r.clicked() {
                    if self.sort == *s {
                        self.descending = !self.descending;
                    } else {
                        self.sort = *s;
                        self.descending = matches!(s, Sort::Size | Sort::Modified);
                    }
                }
            }
            if comparing {
                cell(ui, where_w, 18.0, egui::Label::new(RichText::new("Where").strong().size(11.5)));
            }
            if new_cols {
                cell(ui, new_w, 18.0, egui::Label::new(RichText::new("New files").strong().size(11.5)));
                cell(ui, new_w, 18.0, egui::Label::new(RichText::new("New folders").strong().size(11.5)));
            }
            ui.label(RichText::new("Backup").strong().size(11.5));
        });
        ui.separator();
        let row_h = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .id_salt("details_rows")
            .auto_shrink([false, false])
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for (e, s, side) in &rows[range] {
                    let picked = self.picked.as_deref() == Some(e.full.as_str());
                    let in_source = !matches!(side, Side::OnlyRight | Side::Missing);
                    let r = ui
                        .horizontal(|ui| {
                            ui.set_height(row_h);
                            if side.one_side() {
                                // Only on one side: a pink row.
                                let bg = if style::is_light() {
                                    Color32::from_rgb(255, 222, 222)
                                } else {
                                    Color32::from_rgb(78, 40, 44)
                                };
                                let rect = egui::Rect::from_min_size(
                                    ui.cursor().min,
                                    egui::vec2(ui.available_width(), row_h),
                                );
                                ui.painter().rect_filled(rect, 2, bg);
                            }
                            let m = match s {
                                Status::In => Mark::On,
                                Status::Partly => Mark::Partial,
                                _ => Mark::Off,
                            };
                            if files::tick_box(ui, m, in_source).clicked() && in_source {
                                actions.push(Action::Set(e.full.clone(), !matches!(s, Status::In)));
                            }
                            ui.label(RichText::new(if e.dir { icon::FOLDER } else { icon::FILE }).color(
                                if e.dir { AMBER() } else { MUTED() },
                            ));
                            let mut name = RichText::new(&e.name);
                            if picked {
                                name = name.color(style::ON_TINT()).background_color(ACCENT_BG());
                            } else if matches!(s, Status::Unticked | Status::Rule | Status::New | Status::Outside) {
                                name = name.color(MUTED());
                            }
                            let nr = cell(
                                ui,
                                name_w,
                                row_h,
                                egui::Label::new(name).truncate().sense(Sense::click()),
                            );
                            super::menu::path_menu(&nr, &e.full, e.dir);
                            let size = shown_size(e).map(human_bytes).unwrap_or_default();
                            let c = if e.dir { shown_size(e).map_or(MUTED(), super::sizes::color) } else { MUTED() };
                            cell(ui, 80.0, row_h, egui::Label::new(RichText::new(size).color(c)));
                            if details {
                                cell(
                                    ui,
                                    90.0,
                                    row_h,
                                    egui::Label::new(RichText::new(e.type_name()).color(MUTED())).truncate(),
                                );
                                cell(
                                    ui,
                                    125.0,
                                    row_h,
                                    egui::Label::new(
                                        RichText::new(btu_core::time::date(e.modified)).color(MUTED()),
                                    )
                                    .truncate(),
                                );
                            }
                            if comparing {
                                let c = if side.one_side() || matches!(side, Side::Both(true)) {
                                    AMBER()
                                } else {
                                    MUTED()
                                };
                                cell(ui, where_w, row_h, egui::Label::new(RichText::new(side.word()).size(11.0).color(c)));
                            }
                            if let Some(state) = ctx.new_state {
                                if e.dir && in_source {
                                    let (mut f, mut d, own) = state(&e.full);
                                    let tint = |t: &str| {
                                        RichText::new(t).size(11.0).color(if own { style::TEXT() } else { MUTED() })
                                    };
                                    let a = cell(ui, new_w, row_h, egui::Checkbox::new(&mut f, tint("take")));
                                    let b = cell(ui, new_w, row_h, egui::Checkbox::new(&mut d, tint("take")));
                                    if a.changed() || b.changed() {
                                        news.push(NewAct(e.full.clone(), f, d));
                                    }
                                } else {
                                    cell(ui, new_w, row_h, egui::Label::new(""));
                                    cell(ui, new_w, row_h, egui::Label::new(""));
                                }
                            }
                            ui.label(RichText::new(s.word()).size(11.0).color(s.color()));
                            nr
                        })
                        .inner;
                    if r.clicked() {
                        self.picked = Some(e.full.clone());
                    }
                    if r.double_clicked() && e.dir && in_source {
                        open = Some(e.full.clone());
                    }
                }
            });
        if let Some(o) = &open {
            self.folder = Some(o.clone());
            self.picked = None;
        }
        (actions, open, news)
    }
}

/// A left-aligned cell of a fixed width.
fn cell(ui: &mut egui::Ui, w: f32, h: f32, widget: impl egui::Widget) -> egui::Response {
    ui.allocate_ui_with_layout(
        egui::vec2(w, h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(w);
            ui.add(widget)
        },
    )
    .inner
}

fn properties(ui: &mut egui::Ui, e: &Entry, s: Status) {
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(if e.dir { icon::FOLDER } else { icon::FILE }).size(16.0).color(ACCENT()));
        ui.add(egui::Label::new(RichText::new(&e.name).family(style::semibold()).size(13.5)).truncate());
    });
    egui::Grid::new("file_props_grid")
        .num_columns(2)
        .spacing([14.0, 3.0])
        .show(ui, |ui| {
            let mut row = |k: &str, v: String| {
                ui.label(RichText::new(k).color(MUTED()));
                ui.add(egui::Label::new(v).truncate());
                ui.end_row();
            };
            row("Type", e.type_name());
            row(
                "Location",
                Path::new(&e.full)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            if !e.dir {
                row("Size", format!("{} ({} bytes)", human_bytes(e.size), group(e.size)));
            } else if let Some(s) = super::sizes::get(&e.full) {
                row("Size", super::sizes::describe(&s));
            } else if let Some(b) = super::sizes::bytes(&e.full) {
                row("Size", format!("{} ({} bytes)", human_bytes(b), group(b)));
            }
            row("Created", btu_core::time::date(e.created));
            row("Modified", btu_core::time::date(e.modified));
            row("Opened", btu_core::time::date(e.accessed));
            let a = e.attr_words();
            row("Attributes", if a.is_empty() { "None".into() } else { a.join(", ") });
            row("Backup", s.word().into());
        });
    ui.add_space(4.0);
}

/// 1234567 -> "1,234,567".
pub fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, dir: bool, size: u64, modified: u64) -> Entry {
        Entry {
            name: name.into(),
            full: format!(r"C:\x\{name}"),
            dir,
            size,
            modified,
            created: 0,
            accessed: 0,
            attrs: 0,
        }
    }

    #[test]
    fn folders_come_first_then_the_column() {
        let mut v = vec![e("b.txt", false, 5, 1), e("Z", true, 0, 0), e("a.txt", false, 9, 2), e("A", true, 0, 0)];
        sort(&mut v, Sort::Name, false);
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["A", "Z", "a.txt", "b.txt"]);
        sort(&mut v, Sort::Size, true);
        assert_eq!(v[2].name, "a.txt");
        sort(&mut v, Sort::Modified, false);
        assert_eq!(v[2].name, "b.txt");
    }

    #[test]
    fn types_and_attributes_in_words() {
        let mut x = e("report.PDF", false, 1, 0);
        assert_eq!(x.type_name(), "PDF file");
        x.attrs = HIDDEN | READONLY;
        assert_eq!(x.attr_words(), ["Read-only", "Hidden"]);
        assert_eq!(e(".gitignore", false, 1, 0).type_name(), "File");
        assert_eq!(e("docs", true, 0, 0).type_name(), "Folder");
    }

    #[test]
    fn grouping_digits() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1000), "1,000");
        assert_eq!(group(1234567), "1,234,567");
    }

    #[test]
    fn lists_a_real_folder_with_dates() {
        let d = std::env::temp_dir().join(format!("btu-details-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("f.txt"), b"hello").unwrap();
        let v = list(&d.to_string_lossy()).unwrap();
        assert_eq!(v.len(), 2);
        let f = v.iter().find(|e| e.name == "f.txt").unwrap();
        assert_eq!(f.size, 5);
        assert!(f.modified > 1_600_000_000);
        assert!(v.iter().any(|e| e.dir && e.name == "sub"));
        let _ = std::fs::remove_dir_all(d);
    }
}

//! What a backup leaves out, managed with the mouse: the skipped list on the
//! left, ready-made things to skip on the right. Click a chip to skip it or
//! take it back, or drag it from one side to the other. Folders and files
//! can also be dropped onto the list straight from Explorer.
//!
//! The same view edits a job's own list and the shared list every job can use.

use btu_core::Ignore;
use btu_jobs::typescan::TypeStat;
use btu_scan::human_bytes;
use egui::{self, Color32, Margin, RichText, Stroke, Vec2};

use super::picker::{self, Picker, Target};
use super::style::{self, ACCENT, MUTED, RED, icon};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

/// Groups of file types, offered as one-click chips.
const CATEGORIES: &[(&str, &str, &[&str])] = &[
    (icon::VIDEO, "Videos", &["mp4", "mkv", "avi", "mov", "wmv", "m4v", "webm", "mpg"]),
    (icon::DISC, "Disk images", &["iso", "img", "vhd", "vhdx", "vmdk", "wim", "esd"]),
    (icon::BOX, "Archives", &["zip", "7z", "rar", "tar", "gz", "xz", "cab"]),
    (icon::MUSIC, "Music", &["mp3", "flac", "wav", "m4a", "aac", "ogg", "wma"]),
    (icon::PHOTO, "Camera raw", &["raw", "cr2", "cr3", "nef", "arw", "dng", "orf"]),
    (icon::TERMINAL, "Installers", &["exe", "msi", "msix", "appx", "msu"]),
    (icon::DELETE, "Temp and leftovers", &["tmp", "temp", "bak", "old", "part", "crdownload", "dmp"]),
    (icon::LIST, "Logs", &["log", "etl"]),
    (icon::CODE, "Build output", &["obj", "pdb", "pch", "ipch", "ilk", "pyc", "class"]),
];

/// Folder names that are usually safe to leave out: (shown, rule).
const FOLDERS: &[(&str, &str)] = &[
    ("node_modules", "node_modules/"),
    (".git", ".git/"),
    ("__pycache__", "__pycache__/"),
    (".venv", ".venv/"),
    (".cache", ".cache/"),
    ("Cache", "cache/"),
    ("Temp", "temp/"),
    (".vs", ".vs/"),
    ("$Recycle.Bin", "$recycle.bin/"),
    ("System Volume Information", "system volume information/"),
];

/// File names that are usually junk: (shown, rule).
const FILES: &[(&str, &str)] = &[
    ("Thumbs.db", "thumbs.db"),
    ("desktop.ini", "desktop.ini"),
    ("~$ Office lock files", "~$*"),
    (".DS_Store", ".ds_store"),
    ("pagefile.sys", "pagefile.sys"),
    ("hiberfil.sys", "hiberfil.sys"),
    ("swapfile.sys", "swapfile.sys"),
];

/// How a written rule matches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `name/`: a folder with this name, anywhere.
    Folder,
    /// `name` or `*.x`: a file or folder with this name, anywhere.
    Name,
    /// `a/b`: this path inside each source.
    Path,
    /// `!rule`: back up after all.
    Keep,
}

impl Kind {
    const ALL: [Kind; 4] = [Kind::Folder, Kind::Name, Kind::Path, Kind::Keep];

    fn text(self) -> &'static str {
        match self {
            Kind::Folder => "Folders named",
            Kind::Name => "Files named",
            Kind::Path => "Path in source",
            Kind::Keep => "Keep anyway",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Kind::Folder => icon::FOLDER,
            Kind::Name => icon::FILE,
            Kind::Path => icon::OPEN_FOLDER,
            Kind::Keep => icon::SHIELD,
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Kind::Folder => "node_modules",
            Kind::Name => "*.tmp",
            Kind::Path => "Downloads/*.iso",
            Kind::Keep => "important.tmp",
        }
    }
}

/// One rule as a kind and the words typed for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub kind: Kind,
    pub text: String,
}

impl Rule {
    pub fn parse(rule: &str) -> Rule {
        let r = rule.trim();
        if let Some(rest) = r.strip_prefix('!') {
            return Rule {
                kind: Kind::Keep,
                text: rest.to_string(),
            };
        }
        let core = r.trim_end_matches(['/', '\\']);
        if r.ends_with(['/', '\\']) && !core.contains(['/', '\\']) {
            Rule {
                kind: Kind::Folder,
                text: core.to_string(),
            }
        } else if r.contains(['/', '\\']) {
            Rule {
                kind: Kind::Path,
                text: r.to_string(),
            }
        } else {
            Rule {
                kind: Kind::Name,
                text: r.to_string(),
            }
        }
    }

    /// The rule as `btu_core::ignore` reads it; empty if nothing typed.
    pub fn rule(&self) -> String {
        let t = self.text.trim();
        if t.is_empty() {
            return String::new();
        }
        match self.kind {
            Kind::Folder => format!("{}/", t.trim_end_matches(['/', '\\'])),
            Kind::Name => t.trim_end_matches(['/', '\\']).to_string(),
            Kind::Path if t.contains(['/', '\\']) => t.to_string(),
            Kind::Path => format!("/{t}"),
            Kind::Keep => format!("!{t}"),
        }
    }

    fn problem(&self) -> Option<String> {
        let r = self.rule();
        if r.is_empty() {
            return None;
        }
        Ignore::new().add(&r).err().map(|e| e.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unit {
    Mb,
    Gb,
}

/// A skip list being edited (all but the paths, which belong to the job's
/// tree or the shared list and are passed in).
#[derive(Clone, Debug)]
pub struct Edit {
    pub types: Vec<String>,
    pub rules: Vec<Rule>,
    size_on: bool,
    size: f64,
    unit: Unit,
    new_type: String,
    new_rule: Rule,
}

impl Edit {
    pub fn new(types: &[String], rules: &[String], max_size: Option<u64>) -> Edit {
        let (size_on, size, unit) = match max_size {
            None => (false, 4.0, Unit::Gb),
            Some(b) if b >= GIB => (true, b as f64 / GIB as f64, Unit::Gb),
            Some(b) => (true, b as f64 / MIB as f64, Unit::Mb),
        };
        Edit {
            types: types.to_vec(),
            rules: rules.iter().map(|r| Rule::parse(r)).collect(),
            size_on,
            size,
            unit,
            new_type: String::new(),
            new_rule: Rule {
                kind: Kind::Folder,
                text: String::new(),
            },
        }
    }

    pub fn rules(&self) -> Vec<String> {
        self.rules
            .iter()
            .map(Rule::rule)
            .filter(|r| !r.is_empty())
            .collect()
    }

    pub fn max_size(&self) -> Option<u64> {
        self.size_on.then(|| {
            let unit = match self.unit {
                Unit::Mb => MIB,
                Unit::Gb => GIB,
            };
            (self.size * unit as f64).round().max(1.0) as u64
        })
    }

    /// The first rule that can't be read, as an error.
    pub fn check(&self) -> Result<(), String> {
        for r in &self.rules {
            if let Some(p) = r.problem() {
                return Err(format!("Exclusion: {p}"));
            }
        }
        Ok(())
    }

    /// How many things are skipped (paths counted by the caller).
    pub fn count(&self) -> usize {
        self.types.len() + self.rules().len() + usize::from(self.size_on)
    }

    fn has_type(&self, t: &str) -> bool {
        self.types.iter().any(|x| x.eq_ignore_ascii_case(t))
    }

    fn set_type(&mut self, t: &str, on: bool) {
        let t = t
            .trim()
            .trim_start_matches('*')
            .trim_start_matches('.')
            .to_lowercase();
        if t.is_empty() || t.contains(['/', '\\', '*', '?', ' ']) {
            return;
        }
        if on && !self.has_type(&t) {
            self.types.push(t);
        } else if !on {
            self.types.retain(|x| !x.eq_ignore_ascii_case(&t));
        }
    }

    /// Skip files of this type (`iso`, `.iso` or `*.iso`).
    pub fn add_type(&mut self, t: &str) {
        self.set_type(t, true);
    }

    /// Add an ignore rule if not already present.
    pub fn add_rule(&mut self, rule: &str) {
        self.set_rule(rule, true);
    }

    fn has_rule(&self, rule: &str) -> bool {
        self.rules
            .iter()
            .any(|r| r.rule().eq_ignore_ascii_case(rule))
    }

    fn set_rule(&mut self, rule: &str, on: bool) {
        if on && !self.has_rule(rule) {
            self.rules.push(Rule::parse(rule));
        } else if !on {
            self.rules.retain(|r| !r.rule().eq_ignore_ascii_case(rule));
        }
    }

    fn apply(&mut self, item: &Item, on: bool) {
        match item {
            Item::Type(t) => self.set_type(t, on),
            Item::Rule(r) => self.set_rule(r, on),
        }
    }
}

/// Something that can be dragged between the two sides.
#[derive(Clone, Debug, Hash)]
enum Item {
    Type(String),
    Rule(String),
}

/// Dragged from the right (ready-made) onto the skipped list.
struct AddDrag(Item);
/// Dragged from the skipped list back to the right.
struct RemoveDrag(Item);

/// What the caller has to do after this frame.
pub enum Act {
    AddPath(String),
    /// Back a path up (true) or exclude it (false), from the tree.
    Set(String, bool),
    RemovePath(String),
    /// Show an excluded path in the tree.
    Reveal(String),
    /// Look for the file types in the job's folders.
    Scan,
    /// Open the shared list.
    OpenShared,
}

/// What the view needs besides the list itself.
pub struct Ctx<'a> {
    /// Skipped folders and files (full paths).
    pub paths: &'a [String],
    /// A job's file tree, the same one as in the Files section. When given
    /// it is shown for choosing what to exclude; otherwise a plain list.
    pub tree: Option<(&'a mut super::files::Tree, &'a btu_jobs::selection::Selection)>,
    /// A job's "use the shared list" switch, and how many things it holds.
    pub shared: Option<(&'a mut bool, usize)>,
    /// File types found by the last scan.
    pub found: Option<&'a [TypeStat]>,
    pub scanning: bool,
    pub picker: &'a mut Option<Picker>,
    pub target: Target,
    /// Where the folder picker starts.
    pub start: &'a str,
    /// Words beside the scan button.
    pub scan_label: &'a str,
}

pub fn show(ui: &mut egui::Ui, e: &mut Edit, cx: Ctx) -> Vec<Act> {
    let mut acts = Vec::new();
    let h = ui.available_height();
    let gap = 12.0;
    let has_tree = cx.tree.is_some();
    let left_w = ((ui.available_width() - gap) * 0.52).max(420.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        if let Some((tree, sel)) = cx.tree {
            // The job's folders on the left; the list and ready-made on the right.
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| tree_card(ui, tree, sel, h, &mut acts),
            );
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = gap;
                    let top = ((h - gap) * 0.5).floor();
                    let w = ui.available_width();
                    ui.allocate_ui(Vec2::new(w, top), |ui| {
                        skipped(ui, e, cx.paths, has_tree, cx.shared, cx.picker, cx.target, cx.start, top + 30.0, &mut acts)
                    });
                    let rest = ui.available_height();
                    ui.allocate_ui(Vec2::new(w, rest), |ui| {
                        ready_made(ui, e, cx.found, cx.scanning, cx.scan_label, rest, &mut acts)
                    });
                },
            );
        } else {
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| skipped(ui, e, cx.paths, has_tree, cx.shared, cx.picker, cx.target, cx.start, h, &mut acts),
            );
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| ready_made(ui, e, cx.found, cx.scanning, cx.scan_label, h, &mut acts),
            );
        }
    });
    acts
}

/// The job's folders as a tree, for ticking what to leave out.
fn tree_card(
    ui: &mut egui::Ui,
    tree: &mut super::files::Tree,
    sel: &btu_jobs::selection::Selection,
    h: f32,
    acts: &mut Vec<Act>,
) {
    use btu_jobs::selection::Check;
    use super::files;
    style::card_frame().show(ui, |ui| {
        ui.set_min_height(h - 30.0);
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            style::title(ui, icon::FOLDER, "Folders and files");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if style::icon_button(ui, icon::REFRESH, "Read the folders again").clicked() {
                    tree.refresh();
                }
                style::switch_row(ui, &mut tree.show_files, icon::FILE, "Show files");
            });
        });
        ui.horizontal(|ui| {
            for (c, t) in [
                (Check::Off, "Excluded"),
                (Check::Partial, "Partly"),
                (Check::On, "Backed up"),
            ] {
                files::excl_box(ui, c, false);
                ui.label(RichText::new(t).color(MUTED).size(12.0));
                ui.add_space(6.0);
            }
        });
        ui.add_space(4.0);
        if sel.sources.is_empty() {
            return;
        }
        for a in tree.show(ui, sel, true) {
            let files::Action::Set(p, on) = a;
            acts.push(Act::Set(p, on));
        }
    });
}

/// The left side: everything that is skipped now.
#[allow(clippy::too_many_arguments)]
fn skipped(
    ui: &mut egui::Ui,
    e: &mut Edit,
    paths: &[String],
    has_tree: bool,
    shared: Option<(&mut bool, usize)>,
    pick: &mut Option<Picker>,
    target: Target,
    start: &str,
    h: f32,
    acts: &mut Vec<Act>,
) {
    let files_hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let frame = style::card_frame();
    let (resp, dropped) = ui.dnd_drop_zone::<AddDrag, _>(frame, |ui| {
        ui.set_min_height(h - 30.0);
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical()
            .id_salt("skipped_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    style::title(ui, icon::BLOCK, "Excluded");
                    let n = e.count() + paths.len();
                    if n > 0 {
                        style::badge(ui, &n.to_string(), Color32::WHITE, style::RED_BG);
                    } else {
                        style::badge(ui, "0", MUTED, style::SURFACE2);
                    }
                });

                if let Some((on, n)) = shared {
                    egui::Frame::new()
                        .fill(style::FIELD)
                        .corner_radius(8)
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                style::switch_row(ui, on, icon::COPY, "Shared exclusions");
                                style::badge(ui, &n.to_string(), MUTED, style::SURFACE2);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if style::button(ui, icon::EDIT, "Edit shared list")
                                            .clicked()
                                        {
                                            acts.push(Act::OpenShared);
                                        }
                                    },
                                );
                            });
                        });
                }
                ui.add_space(6.0);

                // File types.
                group(ui, icon::TAG, "File types");
                let mut remove: Option<Item> = None;
                ui.horizontal_wrapped(|ui| {
                    for t in &e.types {
                        let item = Item::Type(t.clone());
                        let c = drag_chip(ui, &item, &format!(".{t}"), true, RED, true);
                        if c.removed || c.clicked {
                            remove = Some(item);
                        }
                    }
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut e.new_type)
                            .hint_text(".type")
                            .desired_width(90.0),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (style::button(ui, icon::ADD, "Add").clicked() || enter)
                        && !e.new_type.trim().is_empty()
                    {
                        for t in e.new_type.clone().split([' ', ',', ';']) {
                            e.set_type(t, true);
                        }
                        e.new_type.clear();
                        if enter {
                            r.request_focus();
                        }
                    }
                });
                if let Some(i) = remove {
                    e.apply(&i, false);
                }
                ui.add_space(10.0);

                // Folders and files.
                group(ui, icon::FOLDER, "Folders and files");
                if paths.is_empty() && has_tree {
                    ui.label(RichText::new("None. Tick them in the tree.").color(MUTED));
                }
                for p in paths {
                    ui.horizontal(|ui| {
                        let is_file = std::path::Path::new(p)
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().contains('.'));
                        ui.label(
                            RichText::new(if is_file { icon::FILE } else { icon::FOLDER })
                                .color(RED),
                        );
                        let text = RichText::new(p).monospace();
                        if has_tree {
                            if ui
                                .add(egui::Label::new(text).sense(egui::Sense::click()))
                                .on_hover_text("Show it in the tree")
                                .clicked()
                            {
                                acts.push(Act::Reveal(p.clone()));
                            }
                        } else {
                            ui.label(text);
                        }
                        if style::icon_button(ui, icon::CLOSE, "Back it up again").clicked() {
                            acts.push(Act::RemovePath(p.clone()));
                        }
                    });
                }
                ui.horizontal(|ui| {
                    picker_button(ui, pick, target, start);
                    style::badge(
                        ui,
                        &style::label(icon::DOWN, "Drop folders here"),
                        MUTED,
                        style::FIELD,
                    );
                });
                if let Some(p) = picker::inline(pick, ui, target) {
                    acts.push(Act::AddPath(p));
                }
                ui.add_space(10.0);

                // Rules.
                group(ui, icon::FILE, "Names and patterns");
                let mut remove_rule = None;
                for (i, r) in e.rules.iter_mut().enumerate() {
                    let problem = r.problem();
                    ui.horizontal(|ui| {
                        kind_box(ui, ("rule_kind", i), &mut r.kind);
                        ui.add(
                            egui::TextEdit::singleline(&mut r.text)
                                .desired_width(220.0)
                                .hint_text(r.kind.hint())
                                .font(egui::TextStyle::Monospace),
                        );
                        if let Some(p) = &problem {
                            ui.label(RichText::new(icon::WARNING).color(RED))
                                .on_hover_text(p);
                        }
                        if style::icon_button(ui, icon::CLOSE, "Remove").clicked() {
                            remove_rule = Some(i);
                        }
                    });
                }
                if let Some(i) = remove_rule {
                    e.rules.remove(i);
                }
                ui.horizontal(|ui| {
                    kind_box(ui, "new_rule_kind", &mut e.new_rule.kind);
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut e.new_rule.text)
                            .desired_width(220.0)
                            .hint_text(e.new_rule.kind.hint())
                            .font(egui::TextStyle::Monospace),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (style::button(ui, icon::ADD, "Add").clicked() || enter)
                        && !e.new_rule.text.trim().is_empty()
                    {
                        let rule = e.new_rule.rule();
                        if !e.has_rule(&rule) {
                            e.rules.push(e.new_rule.clone());
                        }
                        e.new_rule.text.clear();
                    }
                });
                ui.add_space(10.0);

                // Size.
                group(ui, icon::RULER, "Size");
                ui.horizontal(|ui| {
                    style::switch_row(ui, &mut e.size_on, "", "Exclude files bigger than");
                    ui.add_enabled_ui(e.size_on, |ui| {
                        ui.add(
                            egui::DragValue::new(&mut e.size)
                                .range(0.1..=1_000_000.0)
                                .speed(0.1)
                                .max_decimals(1),
                        );
                        egui::ComboBox::from_id_salt("size_unit")
                            .selected_text(match e.unit {
                                Unit::Mb => "MB",
                                Unit::Gb => "GB",
                            })
                            .width(60.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut e.unit, Unit::Mb, "MB");
                                ui.selectable_value(&mut e.unit, Unit::Gb, "GB");
                            });
                    });
                });
            });
    });
    if let Some(d) = dropped {
        e.apply(&d.0, true);
    }
    // Files dragged in from Explorer.
    if files_hovering {
        let r = resp.response.rect.shrink(4.0);
        let p = ui.painter();
        p.rect(
            r,
            10,
            ACCENT.gamma_multiply(0.18),
            Stroke::new(2.0, ACCENT),
            egui::StrokeKind::Inside,
        );
        p.text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            style::label(icon::DOWN, "Drop to exclude"),
            egui::FontId::new(22.0, style::semibold()),
            Color32::WHITE,
        );
    }
}

/// The right side: ready-made things to skip, and the types found in the job.
fn ready_made(
    ui: &mut egui::Ui,
    e: &mut Edit,
    found: Option<&[TypeStat]>,
    scanning: bool,
    scan_label: &str,
    h: f32,
    acts: &mut Vec<Act>,
) {
    let frame = style::card_frame();
    let (_, dropped) = ui.dnd_drop_zone::<RemoveDrag, _>(frame, |ui| {
        ui.set_min_height(h - 30.0);
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical()
            .id_salt("ready_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                style::title(ui, icon::ADD, "Add");

                let mut toggle: Option<(Item, bool)> = None;
                found_types(ui, e, found, scanning, scan_label, acts, &mut toggle);
                ui.add_space(10.0);

                group(ui, icon::TAG, "File types");
                for (ic, name, exts) in CATEGORIES {
                    let all = exts.iter().all(|x| e.has_type(x));
                    ui.horizontal(|ui| {
                        let mut a = all;
                        // In a box as tall as the label beside it, so they line up.
                        let flipped = ui
                            .allocate_ui_with_layout(
                                Vec2::new(40.0, 26.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| style::switch(ui, &mut a).clicked(),
                            )
                            .inner;
                        if flipped {
                            for x in *exts {
                                e.set_type(x, a);
                            }
                        }
                        ui.allocate_ui_with_layout(
                            Vec2::new(170.0, 26.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_width(170.0);
                                ui.label(style::label(ic, name));
                            },
                        );
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 26.0),
                            egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
                            |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                for x in *exts {
                                    let on = e.has_type(x);
                                    let item = Item::Type(x.to_string());
                                    let c = drag_chip(ui, &item, &format!(".{x}"), on, RED, false);
                                    if c.clicked {
                                        toggle = Some((item, !on));
                                    }
                                }
                            },
                        );
                    });
                    ui.add_space(2.0);
                }
                ui.add_space(10.0);

                for (ic, title, list) in [
                    (icon::FOLDER, "Folders", FOLDERS),
                    (icon::FILE, "Files", FILES),
                ] {
                    group(ui, ic, title);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                        for (shown, rule) in list {
                            let on = e.has_rule(rule);
                            let item = Item::Rule(rule.to_string());
                            let c = drag_chip(ui, &item, shown, on, RED, false);
                            if c.clicked {
                                toggle = Some((item, !on));
                            }
                        }
                    });
                    ui.add_space(10.0);
                }

                if let Some((item, on)) = toggle {
                    e.apply(&item, on);
                }
            });
    });
    if let Some(d) = dropped {
        e.apply(&d.0, false);
    }
}

/// Types found in the job's own folders, biggest first.
fn found_types(
    ui: &mut egui::Ui,
    e: &Edit,
    found: Option<&[TypeStat]>,
    scanning: bool,
    scan_label: &str,
    acts: &mut Vec<Act>,
    toggle: &mut Option<(Item, bool)>,
) {
    ui.horizontal(|ui| {
        group(ui, icon::SEARCH, scan_label);
        if scanning {
            super::busy_marker(ui);
        } else if style::button(
            ui,
            icon::SEARCH,
            if found.is_some() { "Look again" } else { "Look" },
        )
        .clicked()
        {
            acts.push(Act::Scan);
        }
    });
    let Some(found) = found else { return };
    if found.is_empty() {
        ui.label(RichText::new("No files").color(MUTED));
        return;
    }
    let top = found.first().map_or(1, |t| t.bytes.max(1));
    egui::Grid::new("found_types")
        .num_columns(4)
        .spacing([10.0, 5.0])
        .show(ui, |ui| {
            for t in found.iter().take(15) {
                let name = if t.ext.is_empty() {
                    "(no type)".to_string()
                } else {
                    format!(".{}", t.ext)
                };
                let on = !t.ext.is_empty() && e.has_type(&t.ext);
                if t.ext.is_empty() {
                    ui.label(RichText::new(name).color(MUTED));
                } else {
                    let item = Item::Type(t.ext.clone());
                    let c = drag_chip(ui, &item, &name, on, RED, false);
                    if c.clicked {
                        *toggle = Some((item, !on));
                    }
                }
                style::bar(
                    ui,
                    160.0,
                    t.bytes as f32 / top as f32,
                    if on { RED } else { ACCENT },
                );
                ui.label(human_bytes(t.bytes));
                ui.label(
                    RichText::new(format!(
                        "{} {}",
                        t.files,
                        if t.files == 1 { "file" } else { "files" }
                    ))
                    .color(MUTED),
                );
                ui.end_row();
            }
        });
}

/// A small group heading inside a card.
fn group(ui: &mut egui::Ui, ic: &str, text: &str) {
    ui.label(
        RichText::new(style::label(ic, text))
            .color(MUTED)
            .size(12.0),
    );
}

/// A chip that can also be dragged to the other side. `skipped`: it sits in
/// the skipped list (dragging it takes it back out).
fn drag_chip(
    ui: &mut egui::Ui,
    item: &Item,
    text: &str,
    on: bool,
    color: Color32,
    skipped: bool,
) -> style::Chip {
    let c = style::chip(ui, text, on, color, skipped, true);
    if let Some(r) = &c.response {
        if skipped {
            r.dnd_set_drag_payload(RemoveDrag(item.clone()));
        } else {
            r.dnd_set_drag_payload(AddDrag(item.clone()));
        }
        // A copy of the chip follows the mouse while it is dragged.
        if r.dragged()
            && let Some(pos) = ui.ctx().pointer_interact_pos()
        {
            let layer = egui::LayerId::new(egui::Order::Tooltip, r.id);
            let rect = egui::Rect::from_center_size(pos, r.rect.size());
            style::paint_chip(
                &ui.ctx().layer_painter(layer),
                rect,
                text,
                true,
                if skipped { MUTED } else { RED },
                false,
                false,
                false,
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        }
    }
    c
}

fn kind_box(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, kind: &mut Kind) {
    egui::ComboBox::from_id_salt(egui::Id::unique(id))
        .selected_text(style::label(kind.icon(), kind.text()))
        .width(170.0)
        .show_ui(ui, |ui| {
            for k in Kind::ALL {
                ui.selectable_value(kind, k, style::label(k.icon(), k.text()));
            }
        });
}

fn picker_button(ui: &mut egui::Ui, slot: &mut Option<Picker>, target: Target, start: &str) {
    if ui
        .add(egui::Button::new(style::label(icon::ADD, "Add a folder")))
        .clicked()
    {
        *slot = Picker::native(target, start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_read_and_write_back() {
        for (text, kind, shown) in [
            ("node_modules/", Kind::Folder, "node_modules"),
            ("*.tmp", Kind::Name, "*.tmp"),
            ("Downloads/*.iso", Kind::Path, "Downloads/*.iso"),
            ("/build", Kind::Path, "/build"),
            ("!keep.tmp", Kind::Keep, "keep.tmp"),
        ] {
            let r = Rule::parse(text);
            assert_eq!((r.kind, r.text.as_str()), (kind, shown), "{text}");
            assert_eq!(r.rule(), text);
        }
        // Changing the kind keeps the words and changes the rule.
        let mut r = Rule::parse("cache/");
        r.kind = Kind::Name;
        assert_eq!(r.rule(), "cache");
        r.kind = Kind::Path;
        assert_eq!(r.rule(), "/cache");
        r.kind = Kind::Keep;
        assert_eq!(r.rule(), "!cache");
    }

    #[test]
    fn edit_types_rules_and_size() {
        let mut e = Edit::new(&["iso".into()], &["node_modules/".into()], Some(4 << 30));
        e.add_type("*.TMP");
        e.add_type(".iso");
        assert_eq!(e.types, ["iso", "tmp"]);
        e.apply(&Item::Rule(".git/".into()), true);
        e.apply(&Item::Rule("NODE_MODULES/".into()), false);
        assert_eq!(e.rules(), [".git/"]);
        assert_eq!(e.max_size(), Some(4 << 30));
        assert_eq!(e.count(), 4);
        e.rules.push(Rule {
            kind: Kind::Path,
            text: "a//b".into(),
        });
        assert!(e.check().is_err());
    }
}

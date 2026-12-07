//! The "what to back up" tree: drives, folders and (optionally) files, each
//! with a tick box that is ticked, part-ticked or empty. Folders are read
//! when they are opened. Only the rows on screen are drawn, so opening a
//! folder with tens of thousands of entries stays smooth.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use btu_jobs::selection::{Check, Selection, norm};
use btu_scan::{drives, human_bytes};
use egui::{self, Color32, RichText, Sense, Stroke, Vec2};

use super::style::{self, ACCENT, AMBER, MUTED, icon};

/// One folder's contents, as read from disk.
struct Listing {
    dirs: Vec<(String, String)>,
    /// Name, full path, size.
    files: Vec<(String, String, u64)>,
    error: Option<String>,
}

/// A folder inside a virtual disk, or the disk file's partitions.
fn read_virtual(dir: &str, l: &mut Listing) {
    let named = |key: &str| -> String {
        let Some(v) = btu_jobs::vdisk::split(dir) else { return key.to_string() };
        match btu_jobs::vdisk::layout(&v.file) {
            Ok((_, layout)) if v.part.is_none() => layout.get(key).map_or_else(|| key.to_string(), btu_jobs::vdisk::part_title),
            _ => key.to_string(),
        }
    };
    match btu_jobs::vdisk::list(dir) {
        Ok(entries) => {
            let parts = btu_jobs::vdisk::split(dir).is_some_and(|v| v.part.is_none());
            for e in entries {
                let full = norm(&format!("{}\\{}", dir.trim_end_matches('\\'), e.name));
                if e.dir {
                    l.dirs.push((if parts { named(&e.name) } else { e.name }, full));
                } else {
                    l.files.push((e.name, full, e.size));
                }
            }
            if !parts {
                l.dirs.sort_by_key(|d| d.0.to_lowercase());
            }
            l.files.sort_by_key(|f| f.0.to_lowercase());
        }
        Err(e) => l.error = Some(e),
    }
}

fn read(dir: &str) -> Listing {
    let mut l = Listing {
        dirs: Vec::new(),
        files: Vec::new(),
        error: None,
    };
    if btu_jobs::vdisk::is_virtual(dir) {
        read_virtual(dir, &mut l);
        return l;
    }
    match std::fs::read_dir(btu_shell::disk_path(dir)) {
        Ok(rd) => {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let full = norm(&Path::new(dir).join(&name).to_string_lossy());
                match e.metadata() {
                    Ok(m) if m.is_dir() => l.dirs.push((name, full)),
                    // A virtual disk opens like a folder: its partitions.
                    Ok(_) if btu_vdisk::is_disk_file(Path::new(&name)) => l.dirs.push((name, full)),
                    Ok(m) => l.files.push((name, full, m.len())),
                    Err(_) => l.files.push((name, full, 0)),
                }
            }
            l.dirs.sort_by_key(|d| d.0.to_lowercase());
            l.files.sort_by_key(|f| f.0.to_lowercase());
        }
        Err(e) => l.error = Some(e.to_string()),
    }
    l
}

/// The folders in `dir` (name as shown, full path), for trees.
pub fn dirs_of(dir: &str) -> Vec<(String, String)> {
    read(dir).dirs
}

/// Full paths of everything in `dir` (for [`Selection::set`]).
pub fn children(dir: &str) -> Vec<String> {
    let l = read(dir);
    l.dirs
        .into_iter()
        .map(|d| d.1)
        .chain(l.files.into_iter().map(|f| f.1))
        .collect()
}

/// Is `path` a file (not a folder, drive or disk file)? Inside a virtual
/// disk too.
fn same_path(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The folder to show for a source: a file's own folder.
pub fn shown_folder(path: &str) -> String {
    if is_file(path) {
        Path::new(&norm(path)).parent().map_or_else(|| path.to_string(), |d| norm(&d.to_string_lossy()))
    } else {
        path.to_string()
    }
}

pub fn is_file(path: &str) -> bool {
    let p = norm(path);
    let Some(parent) = Path::new(&p).parent().map(|d| norm(&d.to_string_lossy())) else { return false };
    read(&parent).files.iter().any(|f| f.1.eq_ignore_ascii_case(&p))
}

#[derive(Default)]
pub struct Tree {
    /// Open folders (lowercase full paths).
    open: HashSet<String>,
    cache: HashMap<String, Listing>,
    drives: Vec<drives::Drive>,
    pub show_files: bool,
    /// The folder last clicked, whose files the pane beside the tree shows.
    pub selected: Option<String>,
    /// Scroll to this folder the next time the tree is drawn.
    scroll_to: Option<String>,
    /// The tree's scroll offset and height, last frame.
    view: (f32, f32),
}

/// What the user did in the tree this frame.
pub enum Action {
    Set(String, bool),
}

enum Row<'a> {
    Drive(&'a drives::Drive, String),
    /// A folder the job backs up, at the top of the exclusions tree.
    Root(&'a str),
    Dir(usize, &'a str, &'a str),
    File(usize, &'a str, &'a str, u64),
    Note(usize, String),
}

impl Tree {
    pub fn refresh(&mut self) {
        self.cache.clear();
        self.drives = drives::list();
    }

    /// Open the folders down to each source, so the selection is in view.
    pub fn reveal(&mut self, sel: &Selection) {
        self.scroll_to = sel.sources.first().map(|s| norm(s).to_lowercase());
        for s in &sel.sources {
            let mut p = Path::new(s);
            while let Some(parent) = p.parent() {
                self.open
                    .insert(norm(&parent.to_string_lossy()).to_lowercase());
                p = parent;
            }
        }
        // Ticked files only show with files shown.
        if sel.sources.iter().any(|s| self.is_file(s)) {
            self.show_files = true;
        }
    }

    /// Open each source itself (the exclusions tree starts at them).
    pub fn open_sources(&mut self, sel: &Selection) {
        for s in &sel.sources {
            self.open.insert(norm(s).to_lowercase());
        }
    }

    /// Open the folders down to `path` and scroll to it.
    pub fn reveal_path(&mut self, path: &str) {
        let p = norm(path);
        self.scroll_to = Some(p.to_lowercase());
        let mut cur = Path::new(&p);
        while let Some(parent) = cur.parent() {
            self.open
                .insert(norm(&parent.to_string_lossy()).to_lowercase());
            cur = parent;
        }
        // A file only shows when files are shown.
        if std::fs::metadata(&p).is_ok_and(|m| m.is_file()) {
            self.show_files = true;
        }
    }

    pub fn set_open(&mut self, path: &str, open: bool) {
        let k = norm(path).to_lowercase();
        if open {
            self.open.insert(k);
        } else {
            self.close(&k);
        }
    }

    /// Close an open folder (lowercase key) and every folder opened below
    /// it, so it opens again with only its own contents showing.
    fn close(&mut self, k: &str) {
        let under = format!("{}\\", k.trim_end_matches('\\'));
        self.open.retain(|o| o != k && !o.starts_with(&under));
    }

    /// Read every open folder reachable from `roots` (the drives when None).
    fn ensure_read(&mut self, roots: Option<&[String]>) {
        if self.drives.is_empty() {
            self.drives = drives::list();
        }
        let mut todo: Vec<String> = match roots {
            Some(r) => r.iter().map(|s| norm(s)).collect(),
            None => self.drives.iter().map(|d| norm(&d.root)).collect(),
        };
        while let Some(dir) = todo.pop() {
            let key = dir.to_lowercase();
            if !self.open.contains(&key) {
                continue;
            }
            let l = self.cache.entry(key).or_insert_with(|| read(&dir));
            todo.extend(l.dirs.iter().map(|d| d.1.clone()));
        }
    }

    /// Is `path` a file? Like [`is_file`], reading each folder once.
    pub fn is_file(&mut self, path: &str) -> bool {
        let p = norm(path);
        let Some(parent) = Path::new(&p).parent().map(|d| norm(&d.to_string_lossy())) else { return false };
        if same_path(&parent, &p) {
            return false;
        }
        let l = self.cache.entry(parent.to_lowercase()).or_insert_with(|| read(&parent));
        l.files.iter().any(|f| f.1.eq_ignore_ascii_case(&p))
    }

    fn rows<'a>(&'a self, roots: Option<&'a [String]>) -> Vec<Row<'a>> {
        let mut rows = Vec::new();
        if let Some(roots) = roots {
            for s in roots {
                let key = norm(s).to_lowercase();
                rows.push(Row::Root(s));
                if self.open.contains(&key) {
                    self.push_children(&key, 1, &mut rows);
                }
            }
            return rows;
        }
        for d in &self.drives {
            let root = norm(&d.root);
            let key = root.to_lowercase();
            rows.push(Row::Drive(d, root));
            if self.open.contains(&key) {
                self.push_children(&key, 1, &mut rows);
            }
        }
        rows
    }

    fn push_children<'a>(&'a self, key: &str, depth: usize, rows: &mut Vec<Row<'a>>) {
        let Some(l) = self.cache.get(key) else { return };
        if let Some(e) = &l.error {
            rows.push(Row::Note(depth, format!("can't open: {e}")));
        }
        for (name, full) in &l.dirs {
            rows.push(Row::Dir(depth, name, full));
            let k = full.to_lowercase();
            if self.open.contains(&k) {
                self.push_children(&k, depth + 1, rows);
            }
        }
        if self.show_files {
            for (name, full, size) in &l.files {
                rows.push(Row::File(depth, name, full, *size));
            }
        } else if !l.files.is_empty() && l.dirs.is_empty() && l.error.is_none() {
            rows.push(Row::Note(depth, format!("{} files", l.files.len())));
        }
    }

    /// Draw the tree, filling the space it is given.
    ///
    /// With `exclusions` the tree starts at the job's own folders and the
    /// boxes show what is left out: a red cross is excluded, a red dash is
    /// partly excluded, an empty box is backed up.
    pub fn show(&mut self, ui: &mut egui::Ui, sel: &Selection, exclusions: bool) -> Vec<Action> {
        let roots = exclusions.then_some(sel.sources.as_slice());
        self.ensure_read(roots);
        let mut actions = Vec::new();
        let mut toggle_open: Option<String> = None;
        let mut select: Option<String> = None;
        let row_h = ui.spacing().interact_size.y;
        let scroll_to = self.scroll_to.take();
        let rows = self.rows(roots);
        let mut area = egui::ScrollArea::vertical()
            .id_salt(if exclusions { "excl_tree" } else { "file_tree" })
            .auto_shrink([false, false]);
        if let Some(target) = scroll_to {
            let at = rows.iter().position(|r| match r {
                Row::Root(full) | Row::Dir(_, _, full) | Row::File(_, _, full, _) => {
                    full.to_lowercase() == target
                }
                _ => false,
            });
            let step = row_h + ui.spacing().item_spacing.y;
            if let Some(off) = at.and_then(|i| reveal_offset(i, step, self.view)) {
                area = area.vertical_scroll_offset(off);
            }
        }
        let out = area
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for row in &rows[range] {
                    ui.horizontal(|ui| {
                        ui.set_height(row_h);
                        let (depth, path, label, is_dir) = match row {
                            Row::Drive(d, root) => {
                                let free = match (d.free, d.total) {
                                    (Some(f), Some(t)) => {
                                        format!("{} free of {}", human_bytes(f), human_bytes(t))
                                    }
                                    _ => "Not ready".into(),
                                };
                                let label = format!(
                                    "{}  {}  ·  {}",
                                    root,
                                    super::drive_words(d),
                                    free
                                );
                                (0, root.as_str(), RichText::new(label).strong(), true)
                            }
                            Row::Root(full) => (0, *full, RichText::new(*full).strong(), true),
                            Row::Dir(depth, name, full) => (*depth, *full, RichText::new(*name), true),
                            Row::File(depth, name, full, _) => (*depth, *full, RichText::new(*name), false),
                            Row::Note(depth, text) => {
                                ui.add_space(*depth as f32 * 18.0 + 18.0 + 30.0);
                                ui.weak(text);
                                return;
                            }
                        };
                        ui.add_space(depth as f32 * 18.0);
                        let open = self.open.contains(&path.to_lowercase());
                        if is_dir {
                            if arrow(ui, open).clicked() {
                                toggle_open = Some(path.to_string());
                            }
                        } else {
                            ui.add_space(18.0);
                        }
                        let state = sel.check(path);
                        if exclusions {
                            if let Row::Root(_) = row {
                                // The folder itself is chosen in Files.
                                ui.add_space(18.0);
                            } else {
                                let r = excl_box(ui, state, true).on_hover_text(match state {
                                    Check::On => "Backed up. Click to exclude it.",
                                    Check::Partial => "Partly excluded. Click to back it all up.",
                                    Check::Off => "Excluded. Click to back it up again.",
                                });
                                if r.clicked() {
                                    // Excluded or part-excluded: back it up again; else exclude it.
                                    actions.push(Action::Set(path.to_string(), state != Check::On));
                                }
                            }
                        } else {
                            let m = match state {
                                Check::On => Mark::On,
                                Check::Partial => Mark::Partial,
                                Check::Off => Mark::Off,
                            };
                            if tick_box(ui, m, true).clicked() {
                                // Part-ticked becomes fully ticked.
                                actions.push(Action::Set(path.to_string(), state != Check::On));
                            }
                        }
                        let (ic, color) = match row {
                            Row::Drive(..) => (icon::DRIVE, MUTED()),
                            Row::Root(_) => (icon::FOLDER, AMBER()),
                            Row::File(..) => (icon::FILE, MUTED()),
                            _ => (icon::FOLDER, if state == Check::Off { MUTED() } else { AMBER() }),
                        };
                        ui.label(RichText::new(ic).color(color));
                        let text = match state {
                            Check::Off if exclusions => label.color(MUTED()).strikethrough(),
                            Check::Off => label.color(ui.visuals().weak_text_color()),
                            _ => label,
                        };
                        let text = if is_dir
                            && self.selected.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(path))
                        {
                            text.color(style::ON_TINT()).background_color(style::ACCENT_BG())
                        } else {
                            text
                        };
                        // The size at the right edge: a file's own, a
                        // folder's once it has been scanned.
                        let row_rect = ui.max_rect();
                        let size = match row {
                            Row::File(_, _, _, size) => Some(*size),
                            _ => super::sizes::get(path).map(|s| s.bytes),
                        };
                        let room = if size.is_some() { super::sizes::right_width() + 8.0 } else { 0.0 };
                        let text_w = (row_rect.right() - ui.cursor().left() - room).max(40.0);
                        let l = ui
                            .scope(|ui| {
                                ui.set_max_width(text_w);
                                ui.add(egui::Label::new(text).truncate().sense(egui::Sense::click()))
                            })
                            .inner;
                        if let Some(b) = size {
                            let of = match row {
                                Row::Drive(..) => None,
                                _ => super::sizes::parent_bytes(path),
                            };
                            let left = l.rect.right() + 6.0;
                            super::sizes::paint_right(ui, row_rect, left, row_rect.right() - 8.0, b, of);
                        }
                        super::menu::path_menu(&l, path, is_dir);
                        if is_dir && l.clicked() {
                            // Show its files beside the tree; a second click on
                            // the picked folder closes it again.
                            let picked = self
                                .selected
                                .as_deref()
                                .is_some_and(|s| s.eq_ignore_ascii_case(path));
                            if !open || picked {
                                toggle_open = Some(path.to_string());
                            }
                            select = Some(path.to_string());
                        }
                    });
                }
            });
        self.view = (out.state.clamped_offset().y, out.inner_rect.height());
        if let Some(p) = select {
            self.selected = Some(p);
        }
        if let Some(p) = toggle_open {
            let k = p.to_lowercase();
            if self.open.contains(&k) {
                self.close(&k);
            } else {
                self.open.insert(k);
            }
        }
        actions
    }
}

/// The scroll offset that brings row `i` into view, or None when it is
/// already in view. `view` is the area's offset and height last frame.
pub(super) fn reveal_offset(i: usize, step: f32, view: (f32, f32)) -> Option<f32> {
    let (off, height) = view;
    let (top, bottom) = (i as f32 * step, (i + 1) as f32 * step);
    if height > 0.0 && top >= off && bottom <= off + height {
        return None;
    }
    // Out of view (or not drawn yet): a little below the top.
    Some((top - (height / 4.0).max(2.0 * step)).max(0.0))
}

/// A small open/closed triangle.
pub(super) fn arrow(ui: &mut egui::Ui, open: bool) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::click());
    let c = r.center();
    let s = 4.5;
    let color = if resp.hovered() {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().text_color()
    };
    let pts = if open {
        vec![
            c + egui::vec2(-s, -s * 0.5),
            c + egui::vec2(s, -s * 0.5),
            c + egui::vec2(0.0, s * 0.7),
        ]
    } else {
        vec![
            c + egui::vec2(-s * 0.5, -s),
            c + egui::vec2(-s * 0.5, s),
            c + egui::vec2(s * 0.7, 0.0),
        ]
    };
    ui.painter()
        .add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
    resp
}

/// How a tick box looks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    On,
    Partial,
    Off,
}

/// A tick box: filled with a tick, filled with a dash, or empty.
pub fn tick_box(ui: &mut egui::Ui, m: Mark, interactive: bool) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(
        Vec2::splat(18.0),
        if interactive { Sense::click() } else { Sense::hover() },
    );
    let p = ui.painter();
    let b = r.shrink(1.0);
    let hover = interactive && resp.hovered();
    match m {
        Mark::Off => {
            p.rect(
                b,
                4,
                style::FIELD(),
                Stroke::new(1.5, if hover { Color32::WHITE } else { Color32::from_gray(110) }),
                egui::StrokeKind::Inside,
            );
        }
        Mark::On | Mark::Partial => {
            let fill = if hover { Color32::from_rgb(110, 165, 255) } else { ACCENT() };
            p.rect_filled(b, 4, fill);
            let st = Stroke::new(2.0, Color32::WHITE);
            let at = |x: f32, y: f32| egui::pos2(b.left() + b.width() * x, b.top() + b.height() * y);
            if m == Mark::On {
                p.line_segment([at(0.24, 0.52), at(0.43, 0.70)], st);
                p.line_segment([at(0.43, 0.70), at(0.77, 0.32)], st);
            } else {
                p.line_segment([at(0.26, 0.5), at(0.74, 0.5)], st);
            }
        }
    }
    resp
}

/// An exclusion box for a path whose backup state is `c`: a red cross when it
/// is left out (`Off`), a red dash when part of it is, empty when backed up.
pub fn excl_box(ui: &mut egui::Ui, c: Check, interactive: bool) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(
        Vec2::splat(18.0),
        if interactive { Sense::click() } else { Sense::hover() },
    );
    let p = ui.painter();
    let b = r.shrink(1.0);
    let hover = interactive && resp.hovered();
    let at = |x: f32, y: f32| egui::pos2(b.left() + b.width() * x, b.top() + b.height() * y);
    let st = Stroke::new(2.0, Color32::WHITE);
    match c {
        Check::On => {
            p.rect(
                b,
                4,
                style::FIELD(),
                Stroke::new(1.5, if hover { style::RED() } else { Color32::from_gray(110) }),
                egui::StrokeKind::Inside,
            );
        }
        Check::Off | Check::Partial => {
            let fill = if hover { Color32::from_rgb(250, 120, 110) } else { style::RED() };
            p.rect_filled(b, 4, fill);
            if c == Check::Off {
                p.line_segment([at(0.3, 0.3), at(0.7, 0.7)], st);
                p.line_segment([at(0.7, 0.3), at(0.3, 0.7)], st);
            } else {
                p.line_segment([at(0.26, 0.5), at(0.74, 0.5)], st);
            }
        }
    }
    resp
}

/// A tick box that only shows (for legends).
pub fn mark(ui: &mut egui::Ui, m: Mark) {
    tick_box(ui, m, false);
}

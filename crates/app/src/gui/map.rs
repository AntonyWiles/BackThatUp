//! PC map: a drive or folder as a tree list, largest first, with a size bar
//! coloured by what can be lost, and a list of the largest files.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use btu_scan::human_bytes;
use btu_scan::map::{self, Category, Node, ScanProgress};
use egui::{self, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, pos2, vec2};

use super::style::{self, AMBER, MUTED, icon};
use super::{App, Done, PickTarget, picker};

/// How many files the Largest files tab lists.
const LARGEST_KEPT: usize = 1000;
const ROW_H: f32 = 20.0;
const INDENT: f32 = 16.0;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum MapTab {
    #[default]
    All,
    Largest,
}

pub struct BigFile {
    pub path: String,
    pub bytes: u64,
    pub modified: u64,
    pub category: Category,
}

#[derive(Default)]
pub struct View {
    pub root_path: String,
    pub root: Option<Node>,
    pub tab: MapTab,
    /// Open folders, as child indexes from the root (the root is `[]`).
    pub open: HashSet<Vec<usize>>,
    pub selected: Option<Vec<usize>>,
    scroll_to: Option<Vec<usize>>,
    pub largest: Vec<BigFile>,
}

impl View {
    pub fn set(&mut self, node: Node) {
        self.largest = largest_files(&node);
        self.root = Some(node);
        self.open.clear();
        self.open.insert(Vec::new());
        self.selected = None;
        self.scroll_to = None;
    }

    /// Open every folder down to `path`, select it and scroll to it.
    pub fn reveal(&mut self, path: Vec<usize>) {
        for n in 0..=path.len() {
            self.open.insert(path[..n].to_vec());
        }
        self.tab = MapTab::All;
        self.selected = Some(path.clone());
        self.scroll_to = Some(path);
    }
}

fn largest_files(root: &Node) -> Vec<BigFile> {
    fn walk(n: &Node, path: &Path, out: &mut Vec<BigFile>) {
        for c in &n.children {
            if c.dir {
                walk(c, &path.join(&c.name), out);
            } else if !c.lumped {
                out.push(BigFile {
                    path: path.join(&c.name).to_string_lossy().into_owned(),
                    bytes: c.bytes,
                    modified: c.modified,
                    category: c.category,
                });
            }
        }
        // Keep memory bounded on big drives.
        if out.len() > LARGEST_KEPT * 4 {
            out.sort_by_key(|f| std::cmp::Reverse(f.bytes));
            out.truncate(LARGEST_KEPT);
        }
    }
    let mut out = Vec::new();
    walk(root, Path::new(&root.name), &mut out);
    out.sort_by_key(|f| std::cmp::Reverse(f.bytes));
    out.truncate(LARGEST_KEPT);
    out
}

/// Full path of the node at `path` (child indexes from the root).
fn full_path(root: &Node, path: &[usize]) -> PathBuf {
    let mut p = PathBuf::from(&root.name);
    let mut n = root;
    for &i in path {
        match n.children.get(i) {
            Some(c) => {
                p.push(&c.name);
                n = c;
            }
            None => break,
        }
    }
    p
}

fn cat_name(c: Category) -> &'static str {
    match c {
        Category::Irreplaceable => "Irreplaceable",
        Category::Rebuildable => "Rebuildable",
        Category::Junk => "Junk",
        Category::Other => "Other",
    }
}

fn color(c: Category) -> Color32 {
    match c {
        Category::Irreplaceable => Color32::from_rgb(64, 160, 96),
        Category::Rebuildable => Color32::from_rgb(70, 110, 170),
        Category::Junk => Color32::from_rgb(205, 105, 60),
        Category::Other => Color32::from_rgb(120, 120, 128),
    }
}

/// Scan `app.map.root_path` in the background.
pub fn start_scan(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    let root = PathBuf::from(app.map.root_path.trim());
    if !root.is_dir() {
        return Err(format!("{} is not a folder", root.display()));
    }
    let progress = Arc::new(ScanProgress::default());
    let (p2, p3, ctx2) = (progress.clone(), progress.clone(), ctx.clone());
    // A ticker so the status line moves while the scan runs.
    std::thread::spawn(move || {
        while Arc::strong_count(&p3) > 2 {
            ctx2.request_repaint();
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    });
    app.spawn(
        ctx,
        format!("Scanning {}", root.display()),
        Some(progress),
        move |_, _| Done::Map(Box::new(map::build(&root, &p2))),
    );
    Ok("scan started".into())
}

fn when(t: u64) -> String {
    if t == 0 {
        return String::new();
    }
    let s = btu_core::time::format(t);
    s.get(..16).unwrap_or(&s).to_string()
}

fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 }
}

/// Column layout: name takes what the fixed columns leave.
struct Cols {
    name: (f32, f32),
    bar: (f32, f32),
    pct: (f32, f32),
    size: (f32, f32),
    files: (f32, f32),
    changed: (f32, f32),
}

impl Cols {
    fn new(r: Rect) -> Self {
        let fixed = [130.0, 86.0, 90.0, 90.0, 130.0];
        let total: f32 = fixed.iter().sum();
        let name_w = (r.width() - total).max(160.0);
        let mut x = r.left();
        let mut next = |w: f32| {
            let c = (x, x + w);
            x += w;
            c
        };
        Cols {
            name: next(name_w),
            bar: next(fixed[0]),
            pct: next(fixed[1]),
            size: next(fixed[2]),
            files: next(fixed[3]),
            changed: next(fixed[4]),
        }
    }
}

fn cell(r: Rect, c: (f32, f32)) -> Rect {
    Rect::from_x_y_ranges(c.0..=c.1, r.y_range())
}

fn text(p: &egui::Painter, r: Rect, right: bool, s: &str, color: Color32) {
    let r = r.shrink2(vec2(6.0, 0.0));
    let (at, align) = if right {
        (r.right_center(), Align2::RIGHT_CENTER)
    } else {
        (r.left_center(), Align2::LEFT_CENTER)
    };
    p.with_clip_rect(r)
        .text(at, align, s, FontId::proportional(13.0), color);
}

/// A bar showing `part` of `whole`, split by category.
fn size_bar(p: &egui::Painter, r: Rect, by_category: [u64; 4], part: u64, whole: u64) {
    let r = r.shrink2(vec2(6.0, 4.0));
    p.rect_filled(r, 2.0, Color32::from_gray(70));
    if whole == 0 || part == 0 {
        return;
    }
    let filled = r.width() * (part as f32 / whole as f32).min(1.0);
    let mut x = r.left();
    for c in Category::ALL {
        let b = by_category[c.index()];
        if b == 0 {
            continue;
        }
        let w = filled * b as f32 / part as f32;
        p.rect_filled(
            Rect::from_x_y_ranges(x..=(x + w), r.y_range()),
            0.0,
            color(c),
        );
        x += w;
    }
}

fn header(ui: &mut egui::Ui, labels: &[(&str, bool)], cols: impl Fn(Rect) -> Vec<Rect>) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 0.0, ui.visuals().faint_bg_color);
    let strong = ui.visuals().strong_text_color();
    for ((label, right), c) in labels.iter().zip(cols(r)) {
        text(p, c, *right, label, strong);
    }
    p.hline(
        r.x_range(),
        r.bottom(),
        Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
    );
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let busy = app.busy();
    let has_map = app.map.root.is_some();
    style::page_header(ui, icon::LAYERS, "PC map", |ui| {
        if has_map {
            style::segmented(
                ui,
                &mut app.map.tab,
                &[
                    (MapTab::Largest, icon::LIST, "Largest files"),
                    (MapTab::All, icon::LAYERS, "All files"),
                ],
            );
        }
    });
    let mut scan = false;
    ui.horizontal(|ui| {
        for d in &app.drives {
            if d.total.is_some()
                && ui
                    .add(egui::Button::new(style::label(icon::DRIVE, &d.root)).selected(
                        app.map.root_path.trim_end_matches('\\').eq_ignore_ascii_case(d.root.trim_end_matches('\\')),
                    ))
                    .clicked()
            {
                app.map.root_path = d.root.clone();
            }
        }
        ui.add_space(6.0);
        ui.add(
            egui::TextEdit::singleline(&mut app.map.root_path)
                .hint_text("Folder")
                .desired_width(420.0),
        );
        picker::button(&mut app.picker, ui, PickTarget::MapRoot, &app.map.root_path);
        if style::primary(ui, !busy && !app.map.root_path.trim().is_empty(), icon::SEARCH, "Scan").clicked() {
            scan = true;
        }
    });
    if let Some(p) = picker::inline(&mut app.picker, ui, PickTarget::MapRoot) {
        app.map.root_path = p;
    }
    if let Some(t) = &app.task
        && let Some(sp) = &t.scan
    {
        *t.status.lock().expect("status lock") = format!(
            "{} files, {}",
            sp.files.load(Ordering::Relaxed),
            human_bytes(sp.bytes.load(Ordering::Relaxed))
        );
    }
    ui.add_space(6.0);

    let Some(root) = app.map.root.as_ref() else {
        // Nothing mapped yet: the drives, to pick one.
        let scanning = app.task.as_ref().is_some_and(|t| t.scan.is_some());
        if let Some(t) = app.task.as_ref().filter(|_| scanning) {
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                super::busy_marker(ui);
                ui.label(RichText::new(&t.title).size(15.0));
                ui.label(RichText::new(t.status.lock().expect("status lock").clone()).color(MUTED));
            });
        } else {
            let drives: Vec<_> = app
                .drives
                .iter()
                .filter_map(|d| Some((d, d.total?, d.free?)))
                .filter(|(_, t, _)| *t > 0)
                .collect();
            let cols = ((ui.available_width() + 10.0) / 420.0).floor().clamp(1.0, 4.0) as usize;
            let w = (ui.available_width() - 10.0 * (cols as f32 - 1.0)) / cols as f32;
            for row in drives.chunks(cols) {
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    for (d, total, free) in row {
                        let used = 1.0 - *free as f32 / *total as f32;
                        ui.allocate_ui_with_layout(
                            egui::vec2(w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                            style::card(ui, |ui| {
                                ui.set_width(w - 22.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(icon::DRIVE).size(18.0).color(style::ACCENT));
                                    ui.label(RichText::new(&d.root).family(style::semibold()).size(15.0));
                                    ui.label(RichText::new(super::drive_words(d)).color(MUTED));
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if style::primary(ui, !busy, icon::SEARCH, "Scan").clicked() {
                                            app.map.root_path = d.root.clone();
                                            scan = true;
                                        }
                                    });
                                });
                                ui.add_space(4.0);
                                style::bar(ui, ui.available_width(), used, if used > 0.9 { style::RED } else { style::ACCENT });
                                ui.label(
                                    RichText::new(format!(
                                        "{} used · {} free of {}",
                                        human_bytes(total - free),
                                        human_bytes(*free),
                                        human_bytes(*total)
                                    ))
                                    .size(11.5)
                                    .color(MUTED),
                                );
                            });
                        });
                    }
                });
                ui.add_space(10.0);
            }
        }
        if scan && let Err(e) = start_scan(app, ctx) {
            app.toast(e, false);
        }
        return;
    };

    let t = root.by_category;
    ui.horizontal(|ui| {
        for c in Category::ALL {
            super::dot(ui, color(c), 5.0);
            ui.label(cat_name(c));
            ui.label(RichText::new(human_bytes(t[c.index()])).color(MUTED));
            ui.add_space(14.0);
        }
    });
    ui.add_space(4.0);

    // "C:\ - 89 GiB free of 299 GiB" for a whole drive.
    let free = app
        .drives
        .iter()
        .find(|d| d.root.eq_ignore_ascii_case(root.name.trim_end_matches('\\')) || d.root.eq_ignore_ascii_case(&root.name))
        .and_then(|d| Some((d.free?, d.total?)));
    match app.map.tab {
        MapTab::All => all_files(&mut app.map, ui, free),
        MapTab::Largest => largest(&app.map, ui),
    }
    if scan && let Err(e) = start_scan(app, ctx) {
        app.toast(e, false);
    }
}

struct Row<'a> {
    depth: usize,
    path: Vec<usize>,
    node: &'a Node,
    parent_bytes: u64,
}

fn push_rows<'a>(
    open: &HashSet<Vec<usize>>,
    node: &'a Node,
    path: &mut Vec<usize>,
    depth: usize,
    out: &mut Vec<Row<'a>>,
) {
    for (i, c) in node.children.iter().enumerate() {
        path.push(i);
        out.push(Row {
            depth,
            path: path.clone(),
            node: c,
            parent_bytes: node.bytes,
        });
        if c.dir && open.contains(path.as_slice()) {
            push_rows(open, c, path, depth + 1, out);
        }
        path.pop();
    }
}

fn all_files(view: &mut View, ui: &mut egui::Ui, free: Option<(u64, u64)>) {
    let Some(root) = view.root.as_ref() else { return };
    let mut rows = vec![Row {
        depth: 0,
        path: Vec::new(),
        node: root,
        parent_bytes: root.bytes,
    }];
    if view.open.contains(&Vec::new()) {
        push_rows(&view.open, root, &mut Vec::new(), 1, &mut rows);
    }

    let col_rects = |r: Rect| {
        let c = Cols::new(r);
        vec![
            cell(r, c.name),
            cell(r, c.bar),
            cell(r, c.pct),
            cell(r, c.size),
            cell(r, c.files),
            cell(r, c.changed),
        ]
    };
    header(
        ui,
        &[
            ("Name", false),
            ("Size proportion", false),
            ("Percentage", true),
            ("Size", true),
            ("Files", true),
            ("Last change", false),
        ],
        col_rects,
    );

    let mut area = egui::ScrollArea::vertical()
        .id_salt("map_tree")
        .auto_shrink([false, false]);
    if let Some(target) = view.scroll_to.take()
        && let Some(i) = rows.iter().position(|r| r.path == target)
    {
        area = area.vertical_scroll_offset((i as f32 - 3.0).max(0.0) * ROW_H);
    }
    let mut toggle: Option<Vec<usize>> = None;
    let mut select: Option<Vec<usize>> = None;
    let selected = view.selected.clone();
    ui.spacing_mut().item_spacing.y = 0.0;
    area.show_rows(ui, ROW_H, rows.len(), |ui, range| {
        let fg = ui.visuals().text_color();
        let sel_bg = ui.visuals().selection.bg_fill;
        let stripe = ui.visuals().faint_bg_color;
        for (n, row) in rows[range.clone()].iter().enumerate() {
            let (r, resp) =
                ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
            let p = ui.painter();
            let c = Cols::new(r);
            let node = row.node;
            if selected.as_ref() == Some(&row.path) {
                p.rect_filled(r, 0.0, sel_bg);
            } else if resp.hovered() {
                p.rect_filled(r, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
            } else if (range.start + n) % 2 == 1 {
                p.rect_filled(r, 0.0, stripe);
            }

            // Name: indent, open arrow, icon, name.
            let name_r = cell(r, c.name);
            let x0 = name_r.left() + 4.0 + row.depth as f32 * INDENT;
            let open = node.dir && view.open.contains(&row.path);
            let arrow_r = Rect::from_center_size(pos2(x0 + 6.0, r.center().y), vec2(12.0, 12.0));
            if node.dir && !node.children.is_empty() {
                let ctr = arrow_r.center();
                let s = 4.0;
                let pts = if open {
                    vec![ctr + vec2(-s, -s * 0.5), ctr + vec2(s, -s * 0.5), ctr + vec2(0.0, s * 0.7)]
                } else {
                    vec![ctr + vec2(-s * 0.5, -s), ctr + vec2(-s * 0.5, s), ctr + vec2(s * 0.7, 0.0)]
                };
                p.add(egui::Shape::convex_polygon(pts, fg, Stroke::NONE));
            }
            let (ic, ic_color) = if node.dir {
                (icon::FOLDER, AMBER)
            } else {
                (icon::FILE, MUTED)
            };
            p.text(
                pos2(x0 + 16.0, r.center().y),
                Align2::LEFT_CENTER,
                ic,
                FontId::proportional(13.0),
                ic_color,
            );
            let label = if row.path.is_empty() {
                match free {
                    Some((f, t)) => format!(
                        "{} - {} free of {} ({:.1}%)",
                        node.name,
                        human_bytes(f),
                        human_bytes(t),
                        pct(f, t)
                    ),
                    None => node.name.clone(),
                }
            } else {
                node.name.clone()
            };
            let label_r = Rect::from_x_y_ranges((x0 + 36.0)..=name_r.right(), r.y_range());
            let name_color = if node.lumped { MUTED } else { fg };
            text(p, label_r.translate(vec2(-6.0, 0.0)), false, &label, name_color);

            size_bar(p, cell(r, c.bar), node.by_category, node.bytes, row.parent_bytes);
            text(p, cell(r, c.pct), true, &format!("{:.2}%", pct(node.bytes, row.parent_bytes)), fg);
            text(p, cell(r, c.size), true, &human_bytes(node.bytes), fg);
            if node.dir || node.lumped {
                text(p, cell(r, c.files), true, &node.files.to_string(), fg);
            }
            text(p, cell(r, c.changed), false, &when(node.modified), fg);

            let resp = resp.on_hover_text(format!(
                "{}\n{}  |  mostly {}",
                node.name,
                human_bytes(node.bytes),
                cat_name(node.dominant())
            ));
            if !node.lumped {
                let full = full_path(root, &row.path);
                super::menu::path_menu(&resp, &full.to_string_lossy(), node.dir);
            }
            if resp.secondary_clicked() {
                select = Some(row.path.clone());
            }
            if resp.clicked() {
                select = Some(row.path.clone());
                let on_arrow = resp
                    .interact_pointer_pos()
                    .is_some_and(|h| arrow_r.expand(3.0).contains(h));
                if node.dir && on_arrow {
                    toggle = Some(row.path.clone());
                }
            }
            if resp.double_clicked() && node.dir {
                toggle = Some(row.path.clone());
            }
        }
    });
    if let Some(p) = toggle
        && !view.open.remove(&p)
    {
        view.open.insert(p);
    }
    if select.is_some() {
        view.selected = select;
    }
}

fn largest(view: &View, ui: &mut egui::Ui) {
    let cols = |r: Rect| {
        let fixed = [90.0, 130.0, 130.0];
        let name_w = (r.width() - fixed.iter().sum::<f32>()).max(200.0);
        let mut x = r.left();
        let mut out = Vec::new();
        for w in [name_w, fixed[0], fixed[1], fixed[2]] {
            out.push(Rect::from_x_y_ranges(x..=(x + w), r.y_range()));
            x += w;
        }
        out
    };
    header(
        ui,
        &[("Name", false), ("Size", true), ("Kind", false), ("Last change", false)],
        cols,
    );
    ui.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::vertical()
        .id_salt("map_largest")
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, view.largest.len(), |ui, range| {
            let fg = ui.visuals().text_color();
            let stripe = ui.visuals().faint_bg_color;
            for (n, f) in view.largest[range.clone()].iter().enumerate() {
                let (r, resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                let p = ui.painter();
                if resp.hovered() {
                    p.rect_filled(r, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
                } else if (range.start + n) % 2 == 1 {
                    p.rect_filled(r, 0.0, stripe);
                }
                let c = cols(r);
                p.text(
                    pos2(c[0].left() + 6.0, r.center().y),
                    Align2::LEFT_CENTER,
                    icon::FILE,
                    FontId::proportional(13.0),
                    MUTED,
                );
                text(p, c[0].translate(vec2(22.0, 0.0)).intersect(c[0]), false, &f.path, fg);
                text(p, c[1], true, &human_bytes(f.bytes), fg);
                let k = c[2].shrink2(vec2(6.0, 0.0));
                p.circle_filled(pos2(k.left() + 5.0, r.center().y), 5.0, color(f.category));
                text(p, k.translate(vec2(10.0, 0.0)), false, cat_name(f.category), fg);
                text(p, c[3], false, &when(f.modified), fg);
                let resp = resp.on_hover_text(&f.path);
                super::menu::path_menu(&resp, &f.path, false);
            }
        });
}

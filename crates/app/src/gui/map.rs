//! PC map: a treemap of a drive or folder, coloured by what can be lost.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use btu_scan::human_bytes;
use btu_scan::map::{self, Category, Node, ScanProgress};
use eframe::egui::{self, Color32, FontId, Rect, Sense, Stroke, StrokeKind};

use super::treemap::squarify;
use super::{App, Done, PickTarget, picker};

#[derive(Default)]
pub struct View {
    pub root_path: String,
    pub root: Option<Node>,
    /// Child indexes from the root down to the folder being shown.
    pub zoom: Vec<usize>,
}

impl View {
    pub fn set(&mut self, node: Node) {
        self.root = Some(node);
        self.zoom.clear();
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

fn shade(c: Color32, f: f32) -> Color32 {
    Color32::from_rgb(
        (c.r() as f32 * f).min(255.0) as u8,
        (c.g() as f32 * f).min(255.0) as u8,
        (c.b() as f32 * f).min(255.0) as u8,
    )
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

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let busy = app.busy();
    ui.horizontal(|ui| {
        ui.label("Map of:");
        for d in &app.drives {
            if d.total.is_some() && ui.small_button(&d.root).clicked() {
                app.map.root_path = d.root.clone();
            }
        }
        ui.add(egui::TextEdit::singleline(&mut app.map.root_path).desired_width(300.0));
        picker::button(&mut app.picker, ui, PickTarget::MapRoot, &app.map.root_path);
        if ui
            .add_enabled(
                !busy && !app.map.root_path.trim().is_empty(),
                egui::Button::new("Scan"),
            )
            .clicked()
        {
            let _ = start_scan(app, ctx);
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

    let Some(root) = app.map.root.as_ref() else {
        ui.add_space(20.0);
        ui.weak("Pick a drive or folder and press Scan.");
        return;
    };

    // Walk down to the zoomed folder, dropping any stale zoom steps.
    let mut node = root;
    let mut crumbs = vec![root.name.clone()];
    let mut valid = 0;
    for &i in &app.map.zoom {
        match node.children.get(i) {
            Some(c) if c.dir => {
                node = c;
                crumbs.push(c.name.clone());
                valid += 1;
            }
            _ => break,
        }
    }
    app.map.zoom.truncate(valid);

    let mut zoom_to: Option<usize> = None;
    let mut zoom_in: Option<usize> = None;
    ui.horizontal_wrapped(|ui| {
        for (i, c) in crumbs.iter().enumerate() {
            if i > 0 {
                ui.label(">");
            }
            if ui.link(c).clicked() {
                zoom_to = Some(i);
            }
        }
        ui.weak(format!(
            "  {} in {} files",
            human_bytes(node.bytes),
            node.files
        ));
    });
    let t = node.by_category;
    ui.horizontal(|ui| {
        for (i, c) in [
            Category::Irreplaceable,
            Category::Rebuildable,
            Category::Junk,
            Category::Other,
        ]
        .into_iter()
        .enumerate()
        {
            super::dot(ui, color(c), 6.0);
            ui.label(format!("{} {}", c.as_str(), human_bytes(t[i])));
            ui.add_space(8.0);
        }
    });

    egui::Panel::right("largest")
        .default_size(280.0)
        .show(ui, |ui| {
            ui.heading("Largest here");
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (i, c) in node.children.iter().enumerate().take(200) {
                    let pct = if node.bytes > 0 {
                        c.bytes as f64 * 100.0 / node.bytes as f64
                    } else {
                        0.0
                    };
                    ui.horizontal(|ui| {
                        super::dot(ui, color(c.dominant()), 5.0);
                        let label = format!(
                            "{}{}  {}  {:.1}%",
                            c.name,
                            if c.dir { "/" } else { "" },
                            human_bytes(c.bytes),
                            pct
                        );
                        let r = ui.selectable_label(false, label);
                        if r.clicked() && c.dir {
                            zoom_in = Some(i);
                        }
                    });
                }
            });
        });

    // The treemap itself.
    let size = ui.available_size();
    let (resp, painter) = ui.allocate_painter(size, Sense::click());
    let area = resp.rect;
    let kids: Vec<(usize, &Node)> = node
        .children
        .iter()
        .enumerate()
        .filter(|(_, c)| c.bytes > 0)
        .collect();
    let rects = squarify(
        &kids.iter().map(|(_, c)| c.bytes as f64).collect::<Vec<_>>(),
        area,
    );
    let hover = resp.hover_pos();
    let mut hovered: Option<(String, u64, Category)> = None;
    let font = FontId::proportional(12.0);

    for ((idx, child), r) in kids.iter().zip(&rects) {
        if r.width() < 1.0 || r.height() < 1.0 {
            continue;
        }
        let base = color(child.dominant());
        painter.rect_filled(*r, 2.0, shade(base, 0.75));
        let inner = r.shrink(1.0);
        let mut detailed = false;
        if child.dir && r.width() > 50.0 && r.height() > 36.0 {
            // Header with the folder name, then its children.
            let header = Rect::from_min_size(inner.min, egui::vec2(inner.width(), 15.0));
            painter.text(
                header.left_center() + egui::vec2(3.0, 0.0),
                egui::Align2::LEFT_CENTER,
                format!("{}  {}", child.name, human_bytes(child.bytes)),
                font.clone(),
                Color32::WHITE,
            );
            let body = Rect::from_min_max(egui::pos2(inner.left(), header.bottom()), inner.max)
                .shrink(1.0);
            let gk: Vec<&Node> = child.children.iter().filter(|c| c.bytes > 0).collect();
            let grects = squarify(&gk.iter().map(|c| c.bytes as f64).collect::<Vec<_>>(), body);
            for (g, gr) in gk.iter().zip(&grects) {
                if gr.width() < 1.0 || gr.height() < 1.0 {
                    continue;
                }
                painter.rect_filled(gr.shrink(0.5), 1.0, color(g.dominant()));
                if gr.width() > 60.0 && gr.height() > 16.0 {
                    painter.with_clip_rect(*gr).text(
                        gr.left_top() + egui::vec2(3.0, 2.0),
                        egui::Align2::LEFT_TOP,
                        &g.name,
                        FontId::proportional(11.0),
                        Color32::from_white_alpha(230),
                    );
                }
                if hover.is_some_and(|h| gr.contains(h)) {
                    hovered = Some((
                        format!("{} > {}", child.name, g.name),
                        g.bytes,
                        g.dominant(),
                    ));
                    painter.rect_stroke(
                        *gr,
                        1.0,
                        Stroke::new(1.5, Color32::WHITE),
                        StrokeKind::Inside,
                    );
                }
            }
            detailed = true;
        } else {
            painter.rect_filled(inner, 2.0, base);
            if r.width() > 50.0 && r.height() > 16.0 {
                painter.with_clip_rect(*r).text(
                    r.left_top() + egui::vec2(3.0, 2.0),
                    egui::Align2::LEFT_TOP,
                    &child.name,
                    font.clone(),
                    Color32::WHITE,
                );
            }
        }
        if let Some(h) = hover
            && r.contains(h)
        {
            if hovered.is_none() || !detailed {
                hovered = Some((child.name.clone(), child.bytes, child.dominant()));
            }
            painter.rect_stroke(
                *r,
                2.0,
                Stroke::new(2.0, Color32::WHITE),
                StrokeKind::Inside,
            );
            if resp.clicked() && child.dir {
                zoom_in = Some(*idx);
            }
        }
    }
    if let Some((name, bytes, cat)) = hovered {
        resp.on_hover_text(format!(
            "{name}\n{}  |  {}\nClick a folder to zoom in.",
            human_bytes(bytes),
            cat.as_str()
        ));
    }

    if let Some(i) = zoom_to {
        app.map.zoom.truncate(i);
    }
    if let Some(i) = zoom_in {
        app.map.zoom.push(i);
    }
}

//! Cleanup tab: look for junk in the known places, show it with sizes, and
//! delete only the groups that are ticked, after asking.

use std::collections::HashSet;

use btu_clean::{Preview, Report, display, known_rules};
use btu_scan::human_bytes;
use egui::{self, Align2, Color32, FontId, Margin, RichText, Sense, Stroke};

use super::style::{self, AMBER, GREEN, MUTED, RED, icon};
use super::{App, Done};

#[derive(Default)]
pub struct View {
    pub preview: Option<Preview>,
    /// Rule ids ticked for deletion.
    pub selected: HashSet<String>,
    /// The "are you sure" window is open.
    pub confirm: bool,
    pub report: Option<Report>,
    /// Groups whose largest files are shown.
    pub open: HashSet<String>,
    /// The kinds of junk there are, by name, before the first look.
    pub rules: Vec<String>,
}

impl View {
    pub fn set_preview(&mut self, p: Preview) {
        // The recycle bin holds things people may still want back: never
        // ticked by default.
        self.selected = p
            .groups
            .iter()
            .filter(|g| g.id != "recycle-bin" && !g.files.is_empty())
            .map(|g| g.id.clone())
            .collect();
        self.preview = Some(p);
        self.confirm = false;
    }

    /// Files and bytes in the ticked groups.
    pub fn chosen(&self) -> (u64, u64) {
        self.preview
            .as_ref()
            .map(|p| {
                p.groups
                    .iter()
                    .filter(|g| self.selected.contains(&g.id))
                    .fold((0, 0), |(n, b), g| (n + g.files.len() as u64, b + g.bytes))
            })
            .unwrap_or((0, 0))
    }
}

pub fn start_scan(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    if app.busy() {
        return Err("something is already running".into());
    }
    app.clean.report = None;
    app.spawn(ctx, "Looking for junk", None, move |set, cancel| {
        Done::CleanPreview(Box::new(btu_clean::preview(
            &known_rules(),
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
    let preview = app.clean.preview.take().ok_or("look for junk first")?;
    let ids: Vec<String> = app.clean.selected.iter().cloned().collect();
    app.clean.confirm = false;
    app.spawn(ctx, format!("Deleting {n} files"), None, move |set, cancel| {
        Done::CleanReport(btu_clean::delete(&preview, &ids, &mut |m| set(m), cancel))
    });
    Ok("deleting (use wait)".into())
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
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
    if scan && let Err(e) = start_scan(app, ctx) {
        app.toast(e, false);
    }

    if let Some(r) = &app.clean.report {
        let ok = r.failed.is_empty();
        let c = if ok { GREEN } else { AMBER };
        egui::Frame::new()
            .fill(c.gamma_multiply(0.14))
            .stroke(Stroke::new(1.0, c.gamma_multiply(0.5)))
            .corner_radius(8)
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(style::label(if ok { icon::DONE } else { icon::WARNING }, &r.summary()))
                        .color(c),
                );
                for f in r.failed.iter().take(10) {
                    ui.label(RichText::new(f).size(11.5).color(MUTED));
                }
            });
        ui.add_space(8.0);
    }

    // The footer: totals and the delete button (asks in place).
    let mut go = false;
    if let Some(p) = &app.clean.preview {
        let (n, bytes) = app.clean.chosen();
        egui::Panel::bottom("clean_footer")
            .frame(egui::Frame::new().inner_margin(Margin::symmetric(4, 8)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} files", p.files())).family(style::semibold()));
                    ui.label(RichText::new(human_bytes(p.bytes())).color(MUTED));
                    if p.cancelled {
                        style::badge(ui, "Cancelled: incomplete", AMBER, style::SURFACE2);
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
                            .fill(if n > 0 && !busy { RED } else { style::SURFACE2 });
                            if ui.add_enabled(!busy && n > 0, b).clicked() {
                                app.clean.confirm = true;
                            }
                        }
                    });
                });
            });
    }

    // The table: every kind of junk, found or not yet looked for.
    let w = ui.available_width().min(1280.0);
    let (files_w, size_w, bar_w) = (110.0, 110.0, 200.0);
    let name_w = (w - files_w - size_w - bar_w - 40.0).max(220.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(30.0);
        style::column_head(ui, name_w, "Kind", false);
        style::column_head(ui, bar_w, "", false);
        style::column_head(ui, files_w, "Files", true);
        style::column_head(ui, size_w, "Size", true);
    });
    ui.separator();

    let Some(p) = &app.clean.preview else {
        if app.clean.rules.is_empty() {
            app.clean.rules = known_rules().into_iter().map(|r| r.name).collect();
        }
        for (i, name) in app.clean.rules.iter().enumerate() {
            let (r, _) = ui.allocate_exact_size(egui::vec2(w, 26.0), Sense::hover());
            if i % 2 == 1 {
                ui.painter().rect_filled(r, 0, style::SURFACE);
            }
            let y = r.center().y;
            ui.painter().text(
                egui::pos2(r.left() + 36.0, y),
                Align2::LEFT_CENTER,
                name,
                FontId::proportional(13.0),
                MUTED,
            );
            for x in [name_w + bar_w + files_w, name_w + bar_w + files_w + size_w] {
                ui.painter().text(
                    egui::pos2(r.left() + 30.0 + x - 6.0, y),
                    Align2::RIGHT_CENTER,
                    "–",
                    FontId::proportional(13.0),
                    MUTED,
                );
            }
        }
        return;
    };

    let biggest = p.groups.iter().map(|g| g.bytes).max().unwrap_or(0).max(1);
    let mut toggles = Vec::new();
    let mut expand = None;
    egui::ScrollArea::vertical()
        .id_salt("clean_groups")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (i, g) in p.groups.iter().enumerate() {
                let open = app.clean.open.contains(&g.id);
                let row = ui.horizontal(|ui| {
                    ui.set_min_height(28.0);
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let rect = ui.max_rect();
                    if i % 2 == 1 {
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(rect.min, egui::vec2(w, 28.0)),
                            0,
                            style::SURFACE,
                        );
                    }
                    ui.add_space(6.0);
                    let mut on = app.clean.selected.contains(&g.id);
                    if ui
                        .add_enabled(!g.files.is_empty(), egui::Checkbox::without_text(&mut on))
                        .changed()
                    {
                        toggles.push((g.id.clone(), on));
                    }
                    ui.add_space(8.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(name_w - 14.0, 28.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(name_w - 14.0);
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let arrow = if g.files.is_empty() {
                                ""
                            } else if open {
                                icon::CHEVRON_DOWN
                            } else {
                                icon::CHEVRON_RIGHT
                            };
                            ui.add_sized(
                                [12.0, 18.0],
                                egui::Label::new(RichText::new(arrow).size(10.0).color(MUTED)),
                            );
                            let name = ui.add(
                                egui::Label::new(
                                    RichText::new(&g.name)
                                        .family(style::semibold())
                                        .color(if g.files.is_empty() { MUTED } else { style::TEXT }),
                                )
                                .sense(Sense::click()),
                            );
                            let roots: Vec<String> =
                                g.roots.iter().map(|r| display(r)).collect();
                            if !roots.is_empty() {
                                name.clone().on_hover_text(roots.join("\n"));
                            }
                            if name.clicked() && !g.files.is_empty() {
                                expand = Some(g.id.clone());
                            }
                            if g.recent > 0 {
                                style::badge(
                                    ui,
                                    &format!("{} newer than {} h kept", g.recent, g.min_age_hours),
                                    MUTED,
                                    style::SURFACE2,
                                );
                            }
                            if g.unreadable > 0 {
                                style::badge(ui, &format!("{} unreadable", g.unreadable), AMBER, style::SURFACE2);
                            }
                            if !g.refused.is_empty() {
                                style::badge(ui, &format!("{} refused", g.refused.len()), AMBER, style::SURFACE2)
                                    .on_hover_text(g.refused.join("\n"));
                            }
                        },
                    );
                    let (br, _) = ui.allocate_exact_size(egui::vec2(bar_w, 28.0), Sense::hover());
                    let br = br.shrink2(egui::vec2(8.0, 10.0));
                    ui.painter().rect_filled(br, 4, style::SURFACE2);
                    if g.bytes > 0 {
                        let mut f = br;
                        f.set_width((br.width() * g.bytes as f32 / biggest as f32).max(3.0));
                        ui.painter().rect_filled(f, 4, style::ACCENT);
                    }
                    let (fr, _) = ui.allocate_exact_size(egui::vec2(files_w, 28.0), Sense::hover());
                    ui.painter().text(
                        fr.right_center() - egui::vec2(6.0, 0.0),
                        Align2::RIGHT_CENTER,
                        g.files.len().to_string(),
                        FontId::proportional(13.0),
                        MUTED,
                    );
                    let (sr, _) = ui.allocate_exact_size(egui::vec2(size_w, 28.0), Sense::hover());
                    ui.painter().text(
                        sr.right_center() - egui::vec2(6.0, 0.0),
                        Align2::RIGHT_CENTER,
                        human_bytes(g.bytes),
                        FontId::new(13.0, style::semibold()),
                        if g.bytes > 0 { style::TEXT } else { MUTED },
                    );
                });
                let _ = row;
                if open {
                    egui::Frame::new()
                        .inner_margin(Margin { left: 58, right: 8, top: 2, bottom: 8 })
                        .show(ui, |ui| {
                            for it in g.largest(15) {
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [90.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(human_bytes(it.size)).size(12.0).color(MUTED),
                                        ),
                                    );
                                    ui.add(
                                        egui::Label::new(RichText::new(display(&it.path)).size(12.0))
                                            .truncate(),
                                    );
                                });
                            }
                            if g.files.len() > 15 {
                                ui.label(
                                    RichText::new(format!("+ {} more", g.files.len() - 15))
                                        .size(12.0)
                                        .color(MUTED),
                                );
                            }
                        });
                }
            }
        });
    for (id, on) in toggles {
        if on {
            app.clean.selected.insert(id);
        } else {
            app.clean.selected.remove(&id);
        }
    }
    if let Some(id) = expand
        && !app.clean.open.remove(&id)
    {
        app.clean.open.insert(id);
    }
    if go && let Err(e) = start_delete(app, ctx) {
        app.toast(e, false);
    }
}

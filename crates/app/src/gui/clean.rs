//! Cleanup tab: look for junk in the known places, show it with sizes, and
//! delete only the groups that are ticked, after asking.

use std::collections::HashSet;

use btu_clean::{Preview, Report, display, known_rules};
use btu_scan::human_bytes;
use eframe::egui::{self, Color32, RichText};

use super::{App, Done};

#[derive(Default)]
pub struct View {
    pub preview: Option<Preview>,
    /// Rule ids ticked for deletion.
    pub selected: HashSet<String>,
    /// The "are you sure" window is open.
    pub confirm: bool,
    pub report: Option<Report>,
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
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!busy, egui::Button::new("Look for junk"))
            .clicked()
            && let Err(e) = start_scan(app, ctx)
        {
            app.toast(e, false);
        }
        ui.weak("Temp files, crash dumps, caches, update downloads, old logs, recycle bin. Nothing is deleted until you confirm.");
    });
    if let Some(r) = &app.clean.report {
        ui.add_space(6.0);
        ui.colored_label(
            if r.failed.is_empty() {
                Color32::from_rgb(70, 170, 90)
            } else {
                Color32::from_rgb(230, 170, 40)
            },
            r.summary(),
        );
        for f in r.failed.iter().take(10) {
            ui.weak(f);
        }
    }
    ui.separator();

    let Some(p) = &app.clean.preview else {
        if app.clean.report.is_none() {
            ui.add_space(20.0);
            ui.weak("Press 'Look for junk' to see what can be cleaned and how much space it frees.");
        }
        return;
    };
    if p.cancelled {
        ui.colored_label(
            Color32::from_rgb(230, 170, 40),
            "The search was cancelled; this list is incomplete.",
        );
    }
    let mut toggles = Vec::new();
    egui::ScrollArea::vertical()
        .max_height(ui.available_height() - 40.0)
        .show(ui, |ui| {
            for g in &p.groups {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let mut on = app.clean.selected.contains(&g.id);
                        if ui
                            .add_enabled(!g.files.is_empty(), egui::Checkbox::without_text(&mut on))
                            .changed()
                        {
                            toggles.push((g.id.clone(), on));
                        }
                        ui.label(RichText::new(&g.name).size(15.0).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(human_bytes(g.bytes)).monospace().strong(),
                            );
                            ui.weak(format!("{} files", g.files.len()));
                        });
                    });
                    ui.weak(&g.about);
                    let mut notes = Vec::new();
                    if g.recent > 0 {
                        notes.push(format!(
                            "{} files ({}) newer than {} hours left alone",
                            g.recent,
                            human_bytes(g.recent_bytes),
                            g.min_age_hours
                        ));
                    }
                    if g.unreadable > 0 {
                        notes.push(format!("{} places couldn't be read", g.unreadable));
                    }
                    if !g.refused.is_empty() {
                        notes.push(format!("{} locations refused", g.refused.len()));
                    }
                    if !notes.is_empty() {
                        ui.weak(notes.join("; "));
                    }
                    if !g.files.is_empty() {
                        egui::CollapsingHeader::new("Largest files")
                            .id_salt(&g.id)
                            .show(ui, |ui| {
                                for i in g.largest(15) {
                                    ui.horizontal(|ui| {
                                        ui.monospace(format!("{:>10}", human_bytes(i.size)));
                                        ui.label(display(&i.path));
                                    });
                                }
                                if g.files.len() > 15 {
                                    ui.weak(format!("... and {} more", g.files.len() - 15));
                                }
                                for e in &g.refused {
                                    ui.weak(format!("refused: {e}"));
                                }
                            });
                    }
                });
                ui.add_space(3.0);
            }
        });
    for (id, on) in toggles {
        if on {
            app.clean.selected.insert(id);
        } else {
            app.clean.selected.remove(&id);
        }
    }
    let (n, bytes) = app.clean.chosen();
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(format!(
            "Found {} files, {} in total.",
            p.files(),
            human_bytes(p.bytes())
        ));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled(
                    !busy && n > 0,
                    egui::Button::new(format!("Delete ticked: {n} files, {}", human_bytes(bytes))),
                )
                .clicked()
            {
                app.clean.confirm = true;
            }
        });
    });

    if app.clean.confirm {
        let mut open = true;
        let mut go = false;
        let mut cancel = false;
        egui::Window::new("Delete junk?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Delete {n} files ({})? This can't be undone.",
                    human_bytes(bytes)
                ));
                ui.weak("Files that are in use, or have changed since the list was made, are left alone.");
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if go {
            if let Err(e) = start_delete(app, ctx) {
                app.toast(e, false);
            }
        } else if cancel || !open {
            app.clean.confirm = false;
        }
    }
}

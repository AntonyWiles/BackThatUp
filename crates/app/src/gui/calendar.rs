//! The Schedule tab: every job's coming week on one screen, with a switch
//! per job and a jump to each job's schedule.

use btu_core::time::Local;
use eframe::egui::{self, Color32, RichText, Sense, Vec2};

use super::editor::{self, Section};
use super::style::{self, ACCENT, GREEN, MUTED, icon};
use super::{App, now_secs, schedule};

pub fn show(app: &mut App, ui: &mut egui::Ui, _ctx: &egui::Context) {
    let now = now_secs();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        style::heading(ui, icon::CALENDAR, "Schedule");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut on = app.agent.is_some();
            ui.horizontal(|ui| {
                style::dot(ui, if on { GREEN } else { Color32::GRAY }, 5.0);
                if style::switch_row(ui, &mut on, icon::TIMER, "Run on schedule while this window is open")
                    .changed()
                {
                    app.set_agent(on);
                }
            });
        });
    });
    ui.add_space(10.0);

    if app.cfg.jobs.is_empty() {
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::INFO).size(20.0).color(MUTED));
                ui.label("No jobs yet");
                if style::primary(ui, true, icon::ADD, "New job").clicked() {
                    editor::open(app, None);
                }
            });
        });
        return;
    }

    let Some(l) = Local::of(now) else { return };
    let midnight = now - (l.hour as u64 * 3600 + l.minute as u64 * 60 + l.second as u64);
    let span = 7 * 86_400;
    let name_w = 300.0;
    let next_w = 230.0;
    let edit_w = 90.0;
    let tl_w = (ui.available_width() - name_w - next_w - edit_w - 60.0).max(280.0);

    // Day names go over the timelines once the first one is placed.
    let (header, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 18.0), Sense::hover());
    let mut tl_x: Option<(f32, f32)> = None;

    let mut toggle = None;
    let mut edit = None;
    egui::ScrollArea::vertical().show(ui, |ui| {
        for (i, job) in app.cfg.jobs.iter().enumerate() {
            style::card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(name_w, 40.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(name_w);
                            let mut on = job.enabled;
                            if style::switch(ui, &mut on).changed() {
                                toggle = Some(i);
                            }
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&job.name)
                                            .family(style::semibold())
                                            .size(15.0),
                                    )
                                    .truncate(),
                                );
                                let mut words = job.schedule.describe();
                                if job.watch {
                                    words.push_str(" + on change");
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(words).size(12.5).color(MUTED),
                                    )
                                    .truncate(),
                                );
                            });
                        },
                    );
                    let runs = if job.enabled {
                        job.schedule.runs_between(midnight, midnight + span)
                    } else {
                        Vec::new()
                    };
                    let r = schedule::timeline(ui, &runs, midnight, span, tl_w, 30.0, Some(now));
                    tl_x.get_or_insert((r.rect.left(), r.rect.width()));
                    ui.allocate_ui_with_layout(
                        Vec2::new(next_w, 30.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(next_w);
                            let text = if !job.enabled {
                                RichText::new(style::label(icon::POWER, "Off")).color(MUTED)
                            } else if let Some(t) = btu_jobs::next_run(job, &app.state, now) {
                                RichText::new(style::label(
                                    icon::CLOCK,
                                    &schedule::next_words(t, now).replace("Next: ", ""),
                                ))
                            } else {
                                RichText::new(style::label(icon::HAND, "When you click Run"))
                                    .color(MUTED)
                            };
                            ui.label(text);
                        },
                    );
                    if style::button(ui, icon::EDIT, "Edit").clicked() {
                        edit = Some(job.name.clone());
                    }
                });
            });
            ui.add_space(6.0);
        }
    });

    if let Some((left, w)) = tl_x {
        for k in 0..7u64 {
            let x = left + w * (k as f32 + 0.5) / 7.0;
            let name = match k {
                0 => "Today".to_string(),
                1 => "Tomorrow".to_string(),
                _ => schedule::day_name(midnight + k * 86_400 + 43_200),
            };
            ui.painter().text(
                egui::pos2(x, header.center().y),
                egui::Align2::CENTER_CENTER,
                name,
                egui::FontId::proportional(12.5),
                if k == 0 { ACCENT } else { MUTED },
            );
        }
    }

    if let Some(i) = toggle {
        app.cfg.jobs[i].enabled = !app.cfg.jobs[i].enabled;
        if let Err(e) = app.store.save(&app.cfg) {
            app.toast(e, false);
        }
    }
    if let Some(name) = edit {
        editor::open_at(app, &name, Section::Schedule);
    }
}

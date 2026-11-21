//! Add or edit a job.

use btu_core::ignore::parse_size;
use btu_jobs::{Job, Kind, Retention, Schedule, Vss};
use eframe::egui::{self, Color32};

use super::{App, PickTarget};

pub struct Editor {
    /// Name of the job being edited (`None` for a new job).
    original: Option<String>,
    name: String,
    kind: Kind,
    pub sources: Vec<String>,
    pub destination: String,
    exclude: String,
    max_size: String,
    schedule: String,
    watch: bool,
    retention: Retention,
    keep_deleted: bool,
    test_restore: u32,
    vss: Vss,
    enabled: bool,
    error: Option<String>,
    confirm_delete: bool,
}

impl Editor {
    pub fn new(job: Option<Job>) -> Editor {
        match job {
            Some(j) => Editor {
                original: Some(j.name.clone()),
                name: j.name,
                kind: j.kind,
                sources: j.sources,
                destination: j.destination,
                exclude: j.exclude.join("\n"),
                max_size: j.max_size.map(|m| m.to_string()).unwrap_or_default(),
                schedule: j.schedule.to_string(),
                watch: j.watch,
                retention: j.retention,
                keep_deleted: j.keep_deleted,
                test_restore: j.test_restore,
                vss: j.vss,
                enabled: j.enabled,
                error: None,
                confirm_delete: false,
            },
            None => Editor {
                original: None,
                name: String::new(),
                kind: Kind::Versioned,
                sources: Vec::new(),
                destination: String::new(),
                exclude: "# One rule per line, e.g.\nnode_modules/\n*.tmp\n".into(),
                max_size: String::new(),
                schedule: "daily 02:00".into(),
                watch: false,
                retention: Retention {
                    daily: 7,
                    weekly: 4,
                    monthly: 12,
                    ..Default::default()
                },
                keep_deleted: true,
                test_restore: 20,
                vss: Vss::Auto,
                enabled: true,
                error: None,
                confirm_delete: false,
            },
        }
    }

    fn build(&self) -> Result<Job, String> {
        let max_size = match self.max_size.trim() {
            "" => None,
            s => Some(parse_size(s).ok_or_else(|| format!("can't read size '{s}' (try 4GiB)"))?),
        };
        let job = Job {
            name: self.name.trim().to_string(),
            kind: self.kind,
            sources: self
                .sources
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            destination: self.destination.trim().to_string(),
            exclude: self
                .exclude
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_owned)
                .collect(),
            max_size,
            schedule: Schedule::parse(&self.schedule)?,
            watch: self.watch,
            retention: if self.kind == Kind::Versioned {
                self.retention
            } else {
                Retention::default()
            },
            keep_deleted: self.keep_deleted,
            test_restore: if self.kind == Kind::Versioned {
                self.test_restore
            } else {
                0
            },
            vss: if self.kind == Kind::Versioned {
                self.vss
            } else {
                Vss::Auto
            },
            enabled: self.enabled,
        };
        job.validate()?;
        Ok(job)
    }
}

pub fn window(app: &mut App, ctx: &egui::Context) {
    let Some(ed) = app.editor.as_mut() else {
        return;
    };
    let mut save = false;
    let mut close = false;
    let mut delete = false;
    let mut pick: Option<PickTarget> = None;

    let title = if ed.original.is_some() {
        "Edit job"
    } else {
        "New job"
    };
    egui::Window::new(title)
        .collapsible(false)
        .default_size([560.0, 600.0])
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Grid::new("job")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Name");
                        ui.text_edit_singleline(&mut ed.name);
                        ui.end_row();

                        ui.label("Type");
                        ui.vertical(|ui| {
                            ui.radio_value(
                                &mut ed.kind,
                                Kind::Versioned,
                                "Versioned: keep every version, deduplicated",
                            );
                            ui.radio_value(
                                &mut ed.kind,
                                Kind::Mirror,
                                "Mirror: destination becomes an exact copy",
                            );
                            ui.radio_value(
                                &mut ed.kind,
                                Kind::Sync,
                                "Sync: two-way, changes on either side",
                            );
                        });
                        ui.end_row();

                        ui.label(if ed.kind == Kind::Sync {
                            "Folder A"
                        } else {
                            "Back up"
                        });
                        ui.vertical(|ui| {
                            let mut remove = None;
                            for (i, s) in ed.sources.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.add(egui::TextEdit::singleline(s).desired_width(340.0));
                                    if ui.small_button("x").on_hover_text("Remove").clicked() {
                                        remove = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove {
                                ed.sources.remove(i);
                            }
                            let one = ed.kind != Kind::Versioned;
                            if (!one || ed.sources.is_empty())
                                && ui.button("Add folder...").clicked()
                            {
                                pick = Some(PickTarget::EditorAddSource);
                            }
                        });
                        ui.end_row();

                        ui.label(match ed.kind {
                            Kind::Versioned => "Repository",
                            Kind::Mirror => "Copy to",
                            Kind::Sync => "Folder B",
                        });
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.destination)
                                    .desired_width(340.0),
                            );
                            if ui.button("Browse...").clicked() {
                                pick = Some(PickTarget::EditorDest);
                            }
                        });
                        ui.end_row();

                        ui.label("When");
                        ui.vertical(|ui| {
                            ui.text_edit_singleline(&mut ed.schedule);
                            ui.weak(
                                "manual, every 30m, every 2h, daily 02:30, weekly mon,thu 21:00",
                            );
                            ui.checkbox(&mut ed.watch, "Also run shortly after files change");
                        });
                        ui.end_row();

                        ui.label("Leave out");
                        ui.vertical(|ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut ed.exclude)
                                    .desired_rows(4)
                                    .desired_width(340.0)
                                    .font(egui::TextStyle::Monospace),
                            );
                            ui.horizontal(|ui| {
                                ui.label("Skip files larger than");
                                ui.add(
                                    egui::TextEdit::singleline(&mut ed.max_size)
                                        .hint_text("e.g. 4GiB")
                                        .desired_width(80.0),
                                );
                            });
                        });
                        ui.end_row();

                        if ed.kind == Kind::Versioned {
                            ui.label("Keep");
                            ui.horizontal_wrapped(|ui| {
                                for (label, v) in [
                                    ("last", &mut ed.retention.last),
                                    ("daily", &mut ed.retention.daily),
                                    ("weekly", &mut ed.retention.weekly),
                                    ("monthly", &mut ed.retention.monthly),
                                    ("yearly", &mut ed.retention.yearly),
                                ] {
                                    ui.add(egui::DragValue::new(v).range(0..=999));
                                    ui.label(label);
                                }
                            });
                            ui.end_row();
                            ui.label("Check");
                            ui.horizontal(|ui| {
                                ui.label("Test-restore");
                                ui.add(
                                    egui::DragValue::new(&mut ed.test_restore).range(0..=10_000),
                                );
                                ui.label("random files after each run");
                            });
                            ui.end_row();
                            ui.label("Open files");
                            ui.horizontal(|ui| {
                                for (v, label, tip) in [
                                    (
                                        Vss::Auto,
                                        "Shadow copy if possible",
                                        "Read from a Volume Shadow Copy when running as administrator, so open and locked files are included and all files are from one moment. Otherwise read the live files.",
                                    ),
                                    (Vss::Require, "Always", "Fail the run if no shadow copy can be made."),
                                    (Vss::Off, "Never", "Always read the live files."),
                                ] {
                                    ui.radio_value(&mut ed.vss, v, label).on_hover_text(tip);
                                }
                            });
                            ui.end_row();
                        } else {
                            ui.label("Safety");
                            ui.checkbox(
                                &mut ed.keep_deleted,
                                "Keep replaced and deleted files in .btu-deleted",
                            );
                            ui.end_row();
                        }
                        ui.label("");
                        ui.checkbox(&mut ed.enabled, "Enabled");
                        ui.end_row();
                    });

                if let Some(e) = &ed.error {
                    ui.colored_label(Color32::from_rgb(220, 70, 60), e);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                    if ed.original.is_some() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ed.confirm_delete {
                                if ui
                                    .button(
                                        egui::RichText::new("Really remove")
                                            .color(Color32::from_rgb(220, 70, 60)),
                                    )
                                    .clicked()
                                {
                                    delete = true;
                                }
                                ui.weak("The backups themselves are not deleted.");
                            } else if ui.button("Remove job").clicked() {
                                ed.confirm_delete = true;
                            }
                        });
                    }
                });
            });
        });

    if let Some(t) = pick {
        let start = if t == PickTarget::EditorDest {
            ed.destination.clone()
        } else {
            ed.sources.last().cloned().unwrap_or_default()
        };
        app.picker = Some(super::picker::Picker::new(t, &start));
        return;
    }
    if close {
        app.editor = None;
        return;
    }
    if delete {
        let name = ed.original.clone().unwrap_or_default();
        app.cfg.jobs.retain(|j| j.name != name);
        match app.store.save(&app.cfg) {
            Ok(()) => app.toast(format!("Removed job '{name}'"), true),
            Err(e) => app.toast(e, false),
        }
        app.editor = None;
        return;
    }
    if save
        && let Err(e) = save_editor(app)
        && let Some(ed) = app.editor.as_mut()
    {
        ed.error = Some(e);
    }
}

/// Validate and save the job in the open editor, then close it.
pub fn save_editor(app: &mut App) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job editor is open")?;
    let job = ed.build()?;
    let original = ed.original.clone();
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
                "sources" => {
                    self.sources = match v {
                        serde_json::Value::Array(a) => a.iter().map(s).collect::<Result<_, _>>()?,
                        other => vec![s(other)?],
                    }
                }
                "destination" => self.destination = s(v)?,
                "exclude" => {
                    self.exclude = match v {
                        serde_json::Value::Array(a) => {
                            a.iter().map(s).collect::<Result<Vec<_>, _>>()?.join("\n")
                        }
                        other => s(other)?,
                    }
                }
                "max_size" => self.max_size = s(v)?,
                "schedule" => self.schedule = s(v)?,
                "watch" => self.watch = b(v)?,
                "keep_last" => self.retention.last = n(v)?,
                "keep_daily" => self.retention.daily = n(v)?,
                "keep_weekly" => self.retention.weekly = n(v)?,
                "keep_monthly" => self.retention.monthly = n(v)?,
                "keep_yearly" => self.retention.yearly = n(v)?,
                "keep_deleted" => self.keep_deleted = b(v)?,
                "test_restore" => self.test_restore = n(v)?,
                "vss" => {
                    self.vss = Vss::parse(&s(v)?).ok_or("vss is auto, off or require")?
                }
                "enabled" => self.enabled = b(v)?,
                other => return Err(format!("unknown editor field '{other}'")),
            }
        }
        Ok(())
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn set_error(&mut self, e: String) {
        self.error = Some(e);
    }

    /// Name of the job being edited (None for a new job).
    pub fn original_name(&self) -> Option<&str> {
        self.original.as_deref()
    }
}

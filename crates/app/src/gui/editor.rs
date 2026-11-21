//! The Jobs tab: the list of jobs on the left, the chosen job's settings in
//! the middle and what it backs up (a tree of tick boxes) on the right.
//! Everything is in the window itself; nothing floats over it.

use btu_core::ignore::parse_size;
use btu_jobs::selection::{Selection, within};
use btu_jobs::{Job, Kind, Retention, Schedule, Vss};
use eframe::egui::{self, Color32, RichText};

use super::files::{self, Action};
use super::{App, PickTarget, dot, job_health, now_secs, picker};

const RED: Color32 = Color32::from_rgb(220, 70, 60);

pub struct Editor {
    /// The job as saved (`None` for a new job), to tell unsaved changes.
    saved: Option<Job>,
    name: String,
    kind: Kind,
    /// Sources and skipped paths, edited in the tree.
    pub sel: Selection,
    pub destination: String,
    skip_types: String,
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
    /// Another job was clicked while this one has unsaved changes.
    switch_to: Option<Option<String>>,
    tree: files::Tree,
}

impl Editor {
    pub fn new(job: Option<Job>) -> Editor {
        let mut ed = match job.clone() {
            Some(j) => Editor {
                saved: None,
                name: j.name.clone(),
                kind: j.kind,
                sel: j.selection(),
                destination: j.destination,
                skip_types: j.skip_types.join(" "),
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
                switch_to: None,
                tree: files::Tree::default(),
            },
            None => Editor {
                saved: None,
                name: String::new(),
                kind: Kind::Versioned,
                sel: Selection::default(),
                destination: String::new(),
                skip_types: String::new(),
                exclude: String::new(),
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
                switch_to: None,
                tree: files::Tree::default(),
            },
        };
        // Compare against the job as this editor would write it, so an
        // untouched job never counts as changed.
        if job.is_some() {
            ed.saved = ed.build().ok();
            if ed.saved.is_none() {
                ed.saved = job;
            }
        }
        ed.tree.reveal(&ed.sel);
        ed
    }

    fn is_new(&self) -> bool {
        self.saved.is_none()
    }

    /// Unsaved changes?
    pub fn dirty(&self) -> bool {
        match &self.saved {
            Some(s) => self.build().ok().as_ref() != Some(s),
            None => true,
        }
    }

    fn build(&self) -> Result<Job, String> {
        let max_size = match self.max_size.trim() {
            "" => None,
            s => Some(parse_size(s).ok_or_else(|| format!("can't read size '{s}' (try 4GiB)"))?),
        };
        let versioned = self.kind == Kind::Versioned;
        let job = Job {
            name: self.name.trim().to_string(),
            kind: self.kind,
            sources: self.sel.sources.clone(),
            // Only skips inside a source mean anything.
            skip: self
                .sel
                .skip
                .iter()
                .filter(|k| self.sel.sources.iter().any(|s| within(k, s)))
                .cloned()
                .collect(),
            skip_types: self
                .skip_types
                .split([' ', ',', ';'])
                .map(|t| t.trim().trim_start_matches('*').trim_start_matches('.'))
                .filter(|t| !t.is_empty())
                .map(str::to_lowercase)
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
            retention: if versioned {
                self.retention
            } else {
                Retention::default()
            },
            keep_deleted: self.keep_deleted,
            test_restore: if versioned { self.test_restore } else { 0 },
            vss: if versioned { self.vss } else { Vss::Auto },
            enabled: self.enabled,
        };
        job.validate()?;
        Ok(job)
    }

    /// Tick or untick a path in the tree. Mirror and sync jobs have exactly
    /// one source, so ticking a folder outside it makes that the source.
    pub fn tick(&mut self, path: &str, on: bool) {
        if on && self.kind != Kind::Versioned && self.sel.source_of(path).is_none() {
            self.sel = Selection::default();
        }
        self.sel.set(path, on, &files::children);
    }
}

/// Open the Jobs tab on a job (`None`: a new one), unless the open one has
/// unsaved changes: then ask first.
pub fn open(app: &mut App, name: Option<&str>) {
    app.tab = super::Tab::Jobs;
    if let Some(ed) = app.editor.as_mut()
        && ed.dirty()
        && ed.saved.as_ref().map(|j| j.name.as_str()) != name
    {
        ed.switch_to = Some(name.map(str::to_owned));
        return;
    }
    let job = name.and_then(|n| app.cfg.jobs.iter().find(|j| j.name == n).cloned());
    app.editor = Some(Editor::new(job));
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    if app.editor.is_none() {
        let first = app.cfg.jobs.first().map(|j| j.name.clone());
        app.editor = Some(Editor::new(
            first.and_then(|n| app.cfg.jobs.iter().find(|j| j.name == n).cloned()),
        ));
    }
    job_list(app, ui);

    let mut save = false;
    let mut revert = false;
    let mut delete = false;
    let mut run = false;
    let busy = app.busy();
    let Some(ed) = app.editor.as_mut() else { return };

    // Unsaved changes and another job was clicked.
    let mut switch: Option<(Option<String>, bool)> = None;
    if let Some(to) = ed.switch_to.clone() {
        egui::Frame::group(ui.style())
            .fill(ui.visuals().extreme_bg_color)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "'{}' has unsaved changes.",
                            if ed.name.is_empty() { "New job" } else { &ed.name }
                        ))
                        .strong(),
                    );
                    if ui.button("Save them").clicked() {
                        switch = Some((to.clone(), true));
                    }
                    if ui.button("Throw them away").clicked() {
                        switch = Some((to.clone(), false));
                    }
                    if ui.button("Keep editing").clicked() {
                        ed.switch_to = None;
                    }
                });
            });
        ui.add_space(4.0);
    }

    // Bottom bar: the actions for this job.
    egui::Panel::bottom("job_actions").show(ui, |ui| {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let dirty = ed.dirty();
            if ui
                .add_enabled(dirty, egui::Button::new(RichText::new("Save").strong()))
                .clicked()
            {
                save = true;
            }
            if !ed.is_new()
                && ui
                    .add_enabled(dirty, egui::Button::new("Undo changes"))
                    .clicked()
            {
                revert = true;
            }
            if !ed.is_new()
                && ui
                    .add_enabled(!busy && !dirty, egui::Button::new("Run now"))
                    .on_disabled_hover_text("Save the changes first")
                    .clicked()
            {
                run = true;
            }
            if let Some(e) = &ed.error {
                ui.colored_label(RED, e);
            } else if dirty && !ed.is_new() {
                ui.weak("Unsaved changes");
            }
            if !ed.is_new() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ed.confirm_delete {
                        if ui.button("Cancel").clicked() {
                            ed.confirm_delete = false;
                        }
                        if ui
                            .button(RichText::new("Really remove").color(RED))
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
        ui.add_space(2.0);
    });

    // Settings on the left of the job area, the file tree on the right.
    egui::Panel::left("job_settings")
        .default_size(620.0)
        .min_size(520.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("job_settings_scroll")
                .show(ui, |ui| settings(ed, &mut app.picker, ui));
        });
    egui::CentralPanel::default().show(ui, |ui| what_to_back_up(ed, ui));

    if let Some((to, keep)) = switch {
        if keep && let Err(e) = save_editor(app) {
            if let Some(ed) = app.editor.as_mut() {
                ed.error = Some(e);
                ed.switch_to = None;
            }
            return;
        }
        app.editor = None;
        open(app, to.as_deref());
        return;
    }
    if revert {
        let saved = app.editor.as_ref().and_then(|e| e.saved.clone());
        let name = saved.map(|j| j.name);
        let job = name.and_then(|n| app.cfg.jobs.iter().find(|j| j.name == n).cloned());
        app.editor = Some(Editor::new(job));
    }
    if delete && let Err(e) = delete_job(app) {
        app.toast(e, false);
    }
    if save
        && let Err(e) = save_editor(app)
        && let Some(ed) = app.editor.as_mut()
    {
        ed.error = Some(e);
    }
    if run && let Some(job) = app.editor.as_ref().and_then(|e| e.saved.clone()) {
        app.run_jobs(ctx, vec![job]);
    }
}

/// The jobs, with their health, and "+ New job".
fn job_list(app: &mut App, ui: &mut egui::Ui) {
    let now = now_secs();
    let current = app
        .editor
        .as_ref()
        .map(|e| e.saved.as_ref().map(|j| j.name.clone()));
    let mut pick: Option<Option<String>> = None;
    egui::Panel::left("job_list")
        .default_size(260.0)
        .min_size(200.0)
        .show(ui, |ui| {
            ui.add_space(4.0);
            if ui
                .selectable_label(current == Some(None), RichText::new("+ New job").strong())
                .clicked()
            {
                pick = Some(None);
            }
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt("job_list_scroll")
                .show(ui, |ui| {
                    for j in &app.cfg.jobs {
                        let (color, health) = job_health(j, &app.state, now);
                        let selected = current.as_ref() == Some(&Some(j.name.clone()));
                        let r = ui
                            .horizontal(|ui| {
                                dot(ui, color, 6.0);
                                ui.selectable_label(
                                    selected,
                                    format!("{}\n{}", j.name, j.kind.as_str()),
                                )
                            })
                            .inner
                            .on_hover_text(health);
                        if r.clicked() && !selected {
                            pick = Some(Some(j.name.clone()));
                        }
                    }
                });
        });
    if let Some(p) = pick {
        open(app, p.as_deref());
    }
}

fn settings(ed: &mut Editor, pick: &mut Option<picker::Picker>, ui: &mut egui::Ui) {
    ui.add_space(4.0);
    ui.heading(if ed.is_new() {
        "New job"
    } else {
        "Job settings"
    });
    ui.add_space(4.0);
    egui::Grid::new("job")
        .num_columns(2)
        .spacing([12.0, 8.0])
        .show(ui, |ui| {
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut ed.name).desired_width(320.0));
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
                ui.radio_value(&mut ed.kind, Kind::Sync, "Sync: two-way, changes on either side");
            });
            ui.end_row();

            ui.label("Destination").on_hover_text(match ed.kind {
                Kind::Versioned => "The folder the backups are kept in (every version)",
                Kind::Mirror => "The folder that becomes an exact copy of the source",
                Kind::Sync => "The folder kept in step with the source, both ways",
            });
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut ed.destination).desired_width(320.0));
                    picker::button(pick, ui, PickTarget::EditorDest, &ed.destination);
                });
                if let Some(p) = picker::inline(pick, ui, PickTarget::EditorDest) {
                    ed.destination = p;
                }
            });
            ui.end_row();

            ui.label("When");
            ui.vertical(|ui| {
                ui.add(egui::TextEdit::singleline(&mut ed.schedule).desired_width(200.0));
                ui.weak("manual, every 30m, every 2h, daily 02:30, weekly mon,thu 21:00");
                ui.checkbox(&mut ed.watch, "Also run shortly after files change");
            });
            ui.end_row();

            ui.label("Leave out");
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label("File types");
                    ui.add(
                        egui::TextEdit::singleline(&mut ed.skip_types)
                            .hint_text("e.g. iso tmp bak")
                            .desired_width(220.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Files larger than");
                    ui.add(
                        egui::TextEdit::singleline(&mut ed.max_size)
                            .hint_text("e.g. 4GiB")
                            .desired_width(80.0),
                    );
                });
                ui.label("Patterns, one per line")
                    .on_hover_text("node_modules/  a folder with this name anywhere\n*.tmp  files whose name matches\n/build  only at the top of a source\n**/cache/**  any depth\n!keep.tmp  take back an earlier rule");
                ui.add(
                    egui::TextEdit::multiline(&mut ed.exclude)
                        .hint_text("node_modules/\n*.tmp")
                        .desired_rows(3)
                        .desired_width(320.0)
                        .font(egui::TextStyle::Monospace),
                );
            });
            ui.end_row();

            if ed.kind == Kind::Versioned {
                ui.label("Keep");
                ui.horizontal(|ui| {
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
                    ui.add(egui::DragValue::new(&mut ed.test_restore).range(0..=10_000));
                    ui.label("random files after each run");
                });
                ui.end_row();
                ui.label("Open files");
                ui.vertical(|ui| {
                    for (v, label, tip) in [
                        (
                            Vss::Auto,
                            "Shadow copy if possible",
                            "Read from a Volume Shadow Copy when running as administrator, so open and locked files are included and all files are from one moment. Otherwise read the live files.",
                        ),
                        (Vss::Require, "Always shadow copy", "Fail the run if no shadow copy can be made."),
                        (Vss::Off, "Never: read the live files", "Always read the live files."),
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
}

/// The tree, with a summary of what is in and what is left out.
fn what_to_back_up(ed: &mut Editor, ui: &mut egui::Ui) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.heading("Source");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Refresh").on_hover_text("Read the folders again").clicked() {
                ed.tree.refresh();
            }
            ui.checkbox(&mut ed.tree.show_files, "Show files");
        });
    });
    ui.weak(if ed.kind == Kind::Versioned {
        "Tick a folder to back it up with everything in it; untick what to leave out inside it."
    } else {
        "Tick the one folder this job copies; untick what to leave out inside it."
    });
    ui.add_space(2.0);

    // What is ticked, and what is left out, under the tree.
    let mut actions: Vec<Action> = Vec::new();
    egui::Panel::bottom("selection_summary")
        .resizable(true)
        .default_size(170.0)
        .min_size(90.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("selection_summary_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    if ed.sel.sources.is_empty() {
                        ui.colored_label(RED, "Nothing ticked yet.");
                    }
                    for s in &ed.sel.sources {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Backed up").strong());
                            ui.monospace(s);
                            if ui.small_button("x").on_hover_text("Untick").clicked() {
                                actions.push(Action::Set(s.clone(), false));
                            }
                        });
                    }
                    for k in &ed.sel.skip {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Left out").color(files::AMBER));
                            ui.monospace(k);
                            if ui
                                .small_button("x")
                                .on_hover_text("Back it up after all")
                                .clicked()
                            {
                                actions.push(Action::Set(k.clone(), true));
                            }
                        });
                    }
                });
        });
    actions.extend(ed.tree.show(ui, &ed.sel));
    for Action::Set(p, on) in actions {
        ed.tick(&p, on);
    }
}

/// Validate and save the job in the open editor.
pub fn save_editor(app: &mut App) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let job = ed.build()?;
    let original = ed.saved.as_ref().map(|j| j.name.clone());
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
    if let Some(ed) = app.editor.as_mut() {
        ed.saved = Some(job);
        ed.error = None;
    }
    Ok(msg)
}

/// Remove the job open in the editor (not its backups).
pub fn delete_job(app: &mut App) -> Result<String, String> {
    let ed = app.editor.as_ref().ok_or("no job is open")?;
    let name = ed
        .saved
        .as_ref()
        .map(|j| j.name.clone())
        .ok_or("this is a new job; nothing to delete")?;
    app.cfg.jobs.retain(|j| j.name != name);
    app.store.save(&app.cfg)?;
    let msg = format!("Removed job '{name}'");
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
        let list = |v: &serde_json::Value| -> Result<Vec<String>, String> {
            match v {
                serde_json::Value::Array(a) => a.iter().map(s).collect(),
                other => Ok(vec![s(other)?]),
            }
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
                "sources" => self.sel = Selection::new(&list(v)?, &self.sel.skip),
                "skip" => self.sel = Selection::new(&self.sel.sources, &list(v)?),
                "skip_types" => self.skip_types = list(v)?.join(" "),
                "destination" => self.destination = s(v)?,
                "exclude" => self.exclude = list(v)?.join("\n"),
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
        self.saved.as_ref().map(|j| j.name.as_str())
    }

    /// Open or close a folder in the tree (the API's `tree_open`).
    pub fn tree_open(&mut self, path: &str, open: bool) {
        self.tree.set_open(path, open);
    }

    pub fn set_show_files(&mut self, on: bool) {
        self.tree.show_files = on;
    }
}

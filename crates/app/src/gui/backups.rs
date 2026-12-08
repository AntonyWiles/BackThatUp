//! Destinations: every job's destination, whether it can be reached, the
//! backup file(s) on it, every version kept there, and when it was last
//! checked. Check, delete versions, give their space back.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btu_core::time;
use btu_jobs::dest::{self, Inspect, ItemKind};
use btu_jobs::{CheckRecord, Job, Kind, runner};
use btu_scan::human_bytes;
use egui::{self, Color32, RichText};

use super::style::{self, ACCENT, AMBER, GREEN, MUTED, RED, icon};
use super::{App, Done, editor, now_secs};

/// One job's destination, as last looked at.
#[derive(Clone, Default)]
struct Entry {
    look: Option<Box<Inspect>>,
    at: Option<Instant>,
    reading: bool,
}

#[derive(Default)]
pub struct View {
    pub selected: Option<String>,
    looks: Arc<Mutex<HashMap<String, Entry>>>,
    /// Versions ticked in the selected job (their ids).
    pub picked: BTreeSet<String>,
    /// Delete was clicked once; the next click deletes.
    pub confirm: bool,
    /// Something changed the destinations (a check, delete, backup): look
    /// at them all again next time the page shows.
    pub dirty: bool,
}

/// Look again after this long while the page is open.
const STALE: Duration = Duration::from_secs(60);
/// Look again after this long anywhere in the app, so backups moved away
/// show on the jobs' health.
const RELOOK: Duration = Duration::from_secs(300);

impl View {
    /// Look at `job`'s destination again, on its own thread (a slow share
    /// holds up nothing else). What was seen before stays shown meanwhile.
    pub fn read(&self, ctx: &egui::Context, job: &Job) {
        {
            let mut l = self.looks.lock().expect("looks");
            let e = l.entry(job.name.clone()).or_default();
            if e.reading {
                return;
            }
            e.reading = true;
        }
        let (looks, job, ctx) = (self.looks.clone(), job.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = dest::inspect(&job);
            looks.lock().expect("looks").insert(
                job.name.clone(),
                Entry { look: Some(Box::new(r)), at: Some(Instant::now()), reading: false },
            );
            ctx.request_repaint();
        });
    }

    /// Look at every job again.
    pub fn read_all(&self, ctx: &egui::Context, jobs: &[Job]) {
        for j in jobs {
            self.read(ctx, j);
        }
    }

    pub fn look(&self, job: &str) -> Option<Inspect> {
        self.looks.lock().expect("looks").get(job).and_then(|e| e.look.as_deref().cloned())
    }

    pub fn reading(&self, job: &str) -> bool {
        self.looks.lock().expect("looks").get(job).is_some_and(|e| e.reading)
    }

    /// Jobs never looked at, looked at a while ago, or whose destination
    /// has changed since.
    pub fn stale(&self, jobs: &[Job]) -> Vec<Job> {
        let l = self.looks.lock().expect("looks");
        jobs.iter()
            .filter(|j| match l.get(&j.name) {
                None => true,
                Some(e) if e.reading => false,
                Some(e) => {
                    e.at.is_none_or(|t| t.elapsed() > STALE)
                        || e.look.as_ref().is_none_or(|i| i.destination != j.destination)
                }
            })
            .cloned()
            .collect()
    }

    /// Look at each job's destination if it never was, was a while ago, or
    /// was before the job's last run (or its destination changed since).
    pub fn look_after_runs(&self, ctx: &egui::Context, jobs: &[Job], state: &btu_jobs::State) {
        let due: Vec<&Job> = {
            let l = self.looks.lock().expect("looks");
            jobs.iter()
                .filter(|j| match l.get(&j.name) {
                    None => true,
                    Some(e) if e.reading => false,
                    Some(e) => e.at.is_none_or(|t| t.elapsed() > RELOOK) || e.look.as_ref().is_none_or(|i| {
                        i.destination != j.destination || state.last.get(&j.name).is_some_and(|r| i.at <= r.finished)
                    }),
                })
                .collect()
        };
        for j in due {
            self.read(ctx, j);
        }
    }

    /// Jobs that have run, whose destination answers but holds none of
    /// their backups (looked at after their last good run; a look in the
    /// same second may have been taken while it was still writing).
    pub fn missing(&self, state: &btu_jobs::State) -> BTreeSet<String> {
        self.looks
            .lock()
            .expect("looks")
            .iter()
            .filter(|(name, e)| {
                e.look.as_ref().is_some_and(|l| {
                    l.reachable
                        && l.problem.is_some()
                        && l.items.is_empty()
                        && state.last_ok.get(*name).is_some_and(|ok| l.at > ok.finished)
                })
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Forget jobs that are gone, so a new job of the same name starts
    /// fresh.
    pub fn retain(&self, jobs: &[Job]) {
        self.looks
            .lock()
            .expect("looks")
            .retain(|k, _| jobs.iter().any(|j| &j.name == k));
    }
}

/// Health of a destination: colour and a few words.
pub fn health(look: Option<&Inspect>, checks: &btu_jobs::Checks, reading: bool) -> (Color32, String) {
    let Some(l) = look else {
        return (MUTED(), if reading { "Reading".into() } else { String::new() });
    };
    if !l.reachable {
        return (RED(), "Not reachable".into());
    }
    let all = [&checks.quick, &checks.full, &checks.source];
    if all.iter().any(|c| c.as_ref().is_some_and(|c| !c.ok)) {
        return (RED(), "Check failed".into());
    }
    let newest_ok = all.into_iter().flatten().map(|c| c.time).max();
    if let Some(p) = &l.problem {
        return (AMBER(), capital(p));
    }
    match newest_ok {
        None => (AMBER(), "Never checked".into()),
        Some(t) => (GREEN(), format!("Checked {}", time::ago(t, now_secs()))),
    }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let busy = app.busy();
    let now = now_secs();
    let jobs = app.cfg.jobs.clone();
    app.backups.retain(&jobs);
    if std::mem::take(&mut app.backups.dirty) {
        app.backups.read_all(ctx, &jobs);
    }
    for j in app.backups.stale(&jobs) {
        app.backups.read(ctx, &j);
    }
    ctx.request_repaint_after(Duration::from_secs(5));

    style::page_header(ui, icon::DRIVE, "Destinations", |ui| {
        if style::button(ui, icon::REFRESH, "Refresh").clicked() {
            app.backups.read_all(ctx, &jobs);
        }
    });
    if jobs.is_empty() {
        ui.label(RichText::new("No jobs").color(MUTED()));
        return;
    }
    if app.backups.selected.as_ref().is_none_or(|s| !jobs.iter().any(|j| &j.name == s)) {
        app.backups.selected = Some(jobs[0].name.clone());
        app.backups.picked.clear();
    }

    // Left: every job's destination.
    egui::Panel::left("dest_jobs")
        .default_size(400.0)
        .min_size(300.0)
        .resizable(true)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("dest_jobs_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for j in &jobs {
                        let look = app.backups.look(&j.name);
                        let checks = app.state.checks_of(&j.name);
                        let (color, words) = health(look.as_ref(), &checks, app.backups.reading(&j.name));
                        let sel = app.backups.selected.as_deref() == Some(j.name.as_str());
                        let r = style::select_card(ui, sel, |ui| {
                            ui.horizontal(|ui| {
                                style::dot(ui, color, 5.0);
                                ui.label(RichText::new(&j.name).family(style::semibold()).size(14.0));
                                let (kic, kword) = editor::kind_word(j.kind);
                                style::badge(ui, &style::label(kic, kword), MUTED(), style::SURFACE2());
                                if look.as_ref().is_some_and(|l| l.network) {
                                    style::badge(ui, "Network", MUTED(), style::SURFACE2());
                                }
                            });
                            ui.add(
                                egui::Label::new(RichText::new(shown_path(j)).size(11.5).color(MUTED())).truncate(),
                            );
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&words).size(12.0).color(color));
                                if let Some(l) = &look {
                                    let mut bits = Vec::new();
                                    if !l.items.is_empty() {
                                        bits.push(format!("{} {}", l.items.len(), version_word(j.kind, l.items.len())));
                                    }
                                    if let Some(s) = l.stored {
                                        bits.push(human_bytes(s));
                                    }
                                    if !bits.is_empty() {
                                        ui.label(RichText::new(format!("·  {}", bits.join("  ·  "))).size(12.0).color(MUTED()));
                                    }
                                }
                            });
                        });
                        if r.clicked() && !sel {
                            app.backups.selected = Some(j.name.clone());
                            app.backups.picked.clear();
                            app.backups.confirm = false;
                        }
                    }
                });
        });

    let Some(job) = app.backups.selected.as_ref().and_then(|s| jobs.iter().find(|j| &j.name == s)).cloned() else {
        return;
    };
    let look = app.backups.look(&job.name);
    let reading = app.backups.reading(&job.name);
    let checks = app.state.checks_of(&job.name);
    let running = runner::is_running(&job.name);
    let can = !busy && !running && look.as_ref().is_some_and(|l| l.reachable);
    let mut act: Option<Act> = None;

    egui::CentralPanel::default().show(ui, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("dest_detail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Where it is.
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        style::title(ui, icon::DRIVE, &job.name);
                        let (color, words) = health(look.as_ref(), &checks, reading);
                        style::badge(ui, &words, color, style::SURFACE2());
                        if running {
                            style::badge(ui, &style::label(icon::PLAY, "Running"), ACCENT(), style::SURFACE2());
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if reading {
                                super::busy_marker(ui);
                            } else if style::button(ui, icon::REFRESH, "Refresh").clicked() {
                                act = Some(Act::Read);
                            }
                            if style::button(ui, icon::OPEN_FOLDER, "Open").clicked() {
                                act = Some(Act::Open);
                            }
                        });
                    });
                    egui::Grid::new("dest_facts").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                        style::caption(ui, "Destination");
                        ui.label(&job.destination);
                        ui.end_row();
                        let Some(l) = &look else {
                            return;
                        };
                        style::caption(ui, "Reachable");
                        if l.reachable {
                            ui.label(RichText::new(style::label(icon::DONE, if l.network { "Yes · network" } else { "Yes" })).color(GREEN()));
                        } else {
                            ui.label(RichText::new(style::label(icon::ERROR, &format!("No · {}", dest::root_of(&job.destination)))).color(RED()));
                        }
                        ui.end_row();
                        if let Some((free, total)) = l.space {
                            style::caption(ui, "Free space");
                            ui.horizontal(|ui| {
                                let used = 1.0 - free as f32 / total.max(1) as f32;
                                style::bar(ui, 160.0, used, if used > 0.9 { RED() } else { ACCENT() });
                                ui.label(format!("{} free of {}", human_bytes(free), human_bytes(total)));
                            });
                            ui.end_row();
                        }
                        for f in &l.files {
                            style::caption(ui, if f.dir { "Folder" } else { "Backup file" });
                            ui.horizontal(|ui| {
                                if f.exists {
                                    ui.label(RichText::new(icon::DONE).color(GREEN()));
                                } else {
                                    ui.label(RichText::new(style::label(icon::ERROR, "Missing")).color(RED()));
                                }
                                ui.label(f.path.display().to_string());
                                if let Some(b) = f.bytes {
                                    ui.label(RichText::new(human_bytes(b)).color(MUTED()));
                                }
                                if let Some(t) = f.modified {
                                    ui.label(RichText::new(format!("modified {}", time::format(t))).color(MUTED()));
                                }
                            });
                            ui.end_row();
                        }
                        if let Some(s) = l.stored {
                            style::caption(ui, "Stored");
                            ui.label(human_bytes(s));
                            ui.end_row();
                        }
                        if let Some(u) = l.unused {
                            style::caption(ui, "Reclaimable");
                            ui.horizontal(|ui| {
                                ui.label(human_bytes(u));
                                // Every backup leaves its old catalog behind: a
                                // few KiB not worth rewriting the file for.
                                if u >= 1 << 20
                                    && ui
                                        .add_enabled(can, egui::Button::new(style::label(icon::BROOM, "Reclaim")))
                                        .clicked()
                                {
                                    act = Some(Act::Reclaim);
                                }
                            });
                            ui.end_row();
                        }
                        if let Some(p) = &l.problem {
                            style::caption(ui, "Problem");
                            ui.label(RichText::new(capital(p)).color(if l.reachable { AMBER() } else { RED() }));
                            ui.end_row();
                        }
                        style::caption(ui, "Looked");
                        ui.label(
                            RichText::new(format!("{} · {} ms", time::ago(l.at, now), l.took_ms)).color(MUTED()),
                        );
                        ui.end_row();
                    });
                });
                ui.add_space(8.0);

                // When it was last checked.
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        style::title(ui, icon::SHIELD, "Checks");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(can, egui::Button::new(style::label(icon::SEARCH, "Full check")))
                                .clicked()
                            {
                                act = Some(Act::Check(true));
                            }
                            if ui
                                .add_enabled(can, egui::Button::new(style::label(icon::CHECK, "Check")))
                                .clicked()
                            {
                                act = Some(Act::Check(false));
                            }
                        });
                    });
                    egui::Grid::new("dest_checks").num_columns(4).spacing([16.0, 6.0]).show(ui, |ui| {
                        for (word, rec) in [
                            ("Quick", &checks.quick),
                            ("Full", &checks.full),
                            ("Against source", &checks.source),
                        ] {
                            check_row(ui, word, rec.as_ref(), now);
                        }
                    });
                });
                ui.add_space(8.0);

                // Every version.
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let items = look.as_ref().map(|l| l.items.clone()).unwrap_or_default();
                    ui.horizontal(|ui| {
                        style::title(ui, icon::HISTORY, version_title(job.kind));
                        style::badge(ui, &items.len().to_string(), MUTED(), style::SURFACE2());
                        if !job.retention.is_empty() {
                            style::badge(
                                ui,
                                &style::label(icon::TIMER, &format!("Keep {}", job.retention.policy().describe())),
                                MUTED(),
                                style::SURFACE2(),
                            );
                        }
                        if let Some(o) = look.as_ref().map(|l| l.others).filter(|&o| o > 0) {
                            style::badge(ui, &format!("{o} of other jobs"), MUTED(), style::SURFACE2());
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let n = app.backups.picked.len();
                            let confirm = app.backups.confirm;
                            if n > 0 {
                                let text = if confirm {
                                    format!("Delete {n} for good")
                                } else {
                                    format!("Delete {n}")
                                };
                                let r = ui.add_enabled_ui(can, |ui| style::danger(ui, confirm, icon::DELETE, &text)).inner;
                                if r.clicked() {
                                    if confirm {
                                        act = Some(Act::Delete);
                                    } else {
                                        app.backups.confirm = true;
                                    }
                                }
                                if style::button(ui, icon::CLOSE, "Clear").clicked() {
                                    app.backups.picked.clear();
                                    app.backups.confirm = false;
                                }
                            }
                            if !items.is_empty() && n < items.len() && style::button(ui, icon::CHECK, "All").clicked() {
                                app.backups.picked = items.iter().map(|i| i.id.clone()).collect();
                                app.backups.confirm = false;
                            }
                        });
                    });
                    ui.add_space(4.0);
                    if items.is_empty() {
                        ui.label(RichText::new(if reading && look.is_none() { "Reading" } else { "None" }).color(MUTED()));
                        return;
                    }
                    let newest = items.last().map(|i| i.id.clone());
                    egui::Grid::new("dest_items")
                        .num_columns(9)
                        .striped(true)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            for h in ["", "", "Date", "", "Type", "Data", "Added", "Holds", ""] {
                                ui.label(RichText::new(h).size(11.5).family(style::semibold()).color(MUTED()));
                            }
                            ui.end_row();
                            for it in items.iter().rev() {
                                let mut on = app.backups.picked.contains(&it.id);
                                if ui.checkbox(&mut on, "").changed() {
                                    if on {
                                        app.backups.picked.insert(it.id.clone());
                                    } else {
                                        app.backups.picked.remove(&it.id);
                                    }
                                    app.backups.confirm = false;
                                }
                                ui.label(RichText::new(short_id(it)).monospace().size(11.5).color(MUTED()));
                                ui.label(time::format(it.time));
                                ui.label(RichText::new(time::ago(it.time, now)).color(MUTED()));
                                ui.horizontal(|ui| {
                                    let fg = if it.kind == ItemKind::Full { ACCENT() } else { MUTED() };
                                    style::badge(ui, it.kind.word(), fg, style::SURFACE2());
                                    if newest.as_ref() == Some(&it.id) {
                                        style::badge(ui, "Newest", GREEN(), style::SURFACE2());
                                    }
                                });
                                ui.label(it.data.map(human_bytes).unwrap_or_default());
                                ui.label(it.added.map(|b| format!("+{}", human_bytes(b))).unwrap_or_default());
                                ui.label(RichText::new(&it.holds).color(MUTED()));
                                if it.errors > 0 {
                                    style::badge(ui, &format!("{} unreadable", it.errors), AMBER(), style::SURFACE2());
                                } else {
                                    ui.label("");
                                }
                                ui.end_row();
                            }
                        });
                });
            });
    });

    if let Some(a) = act {
        let r = act_on(app, ctx, &job, a);
        if let Err(e) = r {
            app.toast(e, false);
        }
    }
}

fn check_row(ui: &mut egui::Ui, word: &str, rec: Option<&CheckRecord>, now: u64) {
    style::caption(ui, word);
    match rec {
        None => {
            ui.label(RichText::new("Never").color(AMBER()));
            ui.label("");
            ui.label("");
        }
        Some(r) => {
            if r.ok {
                ui.label(RichText::new(style::label(icon::DONE, "OK")).color(GREEN()));
            } else {
                ui.label(RichText::new(style::label(icon::ERROR, "Failed")).color(RED()));
            }
            ui.label(format!("{} · {}", time::format(r.time), time::ago(r.time, now)));
            ui.add(egui::Label::new(RichText::new(&r.summary).color(MUTED())).truncate());
        }
    }
    ui.end_row();
}

fn shown_path(j: &Job) -> String {
    if j.kind == Kind::Partition {
        j.backup_file().display().to_string()
    } else {
        j.destination.clone()
    }
}

fn short_id(it: &dest::Item) -> String {
    match it.kind {
        ItemKind::Full | ItemKind::Incremental => format!("#{}", it.id),
        _ => it.short().to_string(),
    }
}

fn version_title(kind: Kind) -> &'static str {
    match kind {
        Kind::Partition | Kind::Git => "Backups",
        Kind::Versioned => "Snapshots",
        Kind::Folders => "Versions",
        _ => "Replaced files",
    }
}

fn version_word(kind: Kind, n: usize) -> &'static str {
    match (kind, n == 1) {
        (Kind::Partition | Kind::Git, true) => "backup",
        (Kind::Partition | Kind::Git, false) => "backups",
        (Kind::Versioned, true) => "snapshot",
        (Kind::Versioned, false) => "snapshots",
        (Kind::Folders, true) => "version",
        (Kind::Folders, false) => "versions",
        (_, true) => "undo folder",
        (_, false) => "undo folders",
    }
}

pub enum Act {
    Read,
    Open,
    Check(bool),
    Delete,
    Reclaim,
}

/// Do what a button asked, on `job` (also the control API's way in).
pub fn act_on(app: &mut App, ctx: &egui::Context, job: &Job, a: Act) -> Result<String, String> {
    let running = || {
        if runner::is_running(&job.name) {
            Err(format!("{} is running", job.name))
        } else {
            Ok(())
        }
    };
    match a {
        Act::Read => {
            app.backups.read(ctx, job);
            Ok("reading".into())
        }
        Act::Open => {
            let p = if job.kind == Kind::Partition {
                job.backup_file().parent().map(|p| p.to_path_buf()).unwrap_or_default()
            } else {
                std::path::PathBuf::from(&job.destination)
            };
            super::restore::explore(&p);
            Ok(p.display().to_string())
        }
        Act::Check(full) => {
            running()?;
            let (store, j) = (app.store.clone(), job.clone());
            app.spawn(ctx, if full { "Full check" } else { "Check" }, None, move |set, cancel| {
                let r = dest::check(&store, &j, full, cancel, &mut |m| set(m));
                Done::Message(r.map(|m| format!("Check OK: {m}")).map_err(|e| format!("Check: {e}")))
            });
            Ok(if full { "full check" } else { "check" }.into())
        }
        Act::Delete => {
            running()?;
            let ids: Vec<String> = app.backups.picked.iter().cloned().collect();
            if ids.is_empty() {
                return Err("nothing chosen".into());
            }
            app.backups.picked.clear();
            app.backups.confirm = false;
            let j = job.clone();
            app.spawn(ctx, "Deleting versions", None, move |_, _| Done::Message(dest::delete(&j, &ids)));
            Ok("deleting".into())
        }
        Act::Reclaim => {
            running()?;
            let j = job.clone();
            app.spawn(ctx, "Reclaiming space", None, move |set, _| {
                Done::Message(dest::reclaim(&j, &mut |m| set(m)))
            });
            Ok("reclaiming".into())
        }
    }
}

/// The page, for the control API.
pub fn state_json(app: &App) -> serde_json::Value {
    use serde_json::json;
    let v = &app.backups;
    json!({
        "selected": v.selected,
        "picked": v.picked.iter().collect::<Vec<_>>(),
        "confirm": v.confirm,
        "jobs": app.cfg.jobs.iter().map(|j| {
            let look = v.look(&j.name);
            let checks = app.state.checks_of(&j.name);
            let (_, words) = health(look.as_ref(), &checks, v.reading(&j.name));
            let rec = |r: &Option<CheckRecord>| r.as_ref().map(|r| json!({"time": r.time, "ok": r.ok, "summary": r.summary}));
            json!({
                "name": j.name,
                "health": words,
                "reading": v.reading(&j.name),
                "checks": {"quick": rec(&checks.quick), "full": rec(&checks.full), "source": rec(&checks.source)},
                "look": look.map(|l| json!({
                    "reachable": l.reachable,
                    "network": l.network,
                    "problem": l.problem,
                    "space": l.space,
                    "stored": l.stored,
                    "unused": l.unused,
                    "others": l.others,
                    "files": l.files.iter().map(|f| json!({"path": f.path, "exists": f.exists, "bytes": f.bytes, "modified": f.modified})).collect::<Vec<_>>(),
                    "items": l.items.iter().map(|i| json!({
                        "id": i.id, "time": i.time, "kind": i.kind.word(), "data": i.data,
                        "added": i.added, "files": i.files, "holds": i.holds, "errors": i.errors,
                    })).collect::<Vec<_>>(),
                })),
            })
        }).collect::<Vec<_>>(),
    })
}

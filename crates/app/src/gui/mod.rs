//! The window: dashboard, jobs, restore, PC map, cleanup and log, drawn with
//! egui inside the same executable as the command line.

mod api;
mod calendar;
mod clean;
mod editor;
mod files;
mod map;
mod picker;
mod raster;
mod restore;
mod schedule;
mod skip;
mod skiplist;
mod soft;
mod style;
mod treemap;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btu_core::Snapshot;
use btu_core::time;
use btu_jobs::{Config, Job, Schedule, State, Store, TypeStat, runner};
use btu_scan::map::{Node, ScanProgress};
use btu_scan::{drives, human_bytes};
use eframe::egui::{self, Color32, Margin, RichText, Sense, Stroke};
use winit::event_loop::ActiveEventLoop;

pub use picker::Target as PickTarget;
use style::{ACCENT, ACCENT_BG, AMBER, GREEN, MUTED, RED, SURFACE, icon};

/// Window size at start and the smallest it can be made. Laid out for
/// 1920x1080 and larger screens.
pub const DEFAULT_SIZE: [f32; 2] = [1600.0, 960.0];
pub const MIN_SIZE: [f32; 2] = [1200.0, 720.0];

/// Open the window. With `api`, also serve the control API (see `api.rs`).
///
/// Draws with the GPU through wgpu, unless the only adapter wgpu finds is a
/// software one (VMs, Remote Desktop): then egui is drawn on the CPU by our
/// own renderer (`soft.rs`), which is many times faster there.
/// `BTU_RENDERER=software` or `=gpu` overrides the choice.
pub fn run(store: Store, api: bool) -> Result<(), String> {
    let software = match std::env::var("BTU_RENDERER").as_deref() {
        Ok("software") => Some("BTU_RENDERER=software".to_string()),
        Ok("gpu") => None,
        _ => soft::wgpu_is_software(),
    };
    if let Some(why) = software {
        return soft::run(Box::new(move |ctx| {
            let mut app = App::new(store, ctx, api);
            app.perf.renderer = format!("software, drawn by btu (instead of: {why})");
            app
        }));
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("BackThatUp")
            .with_inner_size(DEFAULT_SIZE)
            .with_min_inner_size(MIN_SIZE),
        ..Default::default()
    };
    let event_loop = winit::event_loop::EventLoop::<eframe::UserEvent>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    let eframe_app = eframe::create_native(
        "BackThatUp",
        options,
        Box::new(move |cc| {
            let mut app = App::new(store, &cc.egui_ctx, api);
            app.perf.renderer = cc
                .wgpu_render_state
                .as_ref()
                .map(|rs| {
                    let i = rs.adapter.get_info();
                    format!("{} ({:?}, {:?})", i.name, i.backend, i.device_type)
                })
                .unwrap_or_default();
            Ok(Box::new(app))
        }),
        &event_loop,
    );
    event_loop
        .run_app(&mut NoRepaintOnMove(eframe_app))
        .map_err(|e| e.to_string())
}

/// Passes every event to eframe except "the window moved".
///
/// egui repaints on every move, and on Windows eframe paints right inside the
/// event handler, so the window can't move again until the frame is drawn.
/// Without a GPU (a VM, Remote Desktop) Windows draws in software and each
/// frame takes 25-150 ms, so dragging the window crawled. Moving a window
/// doesn't change what is in it (the desktop compositor moves the picture),
/// so there is nothing to repaint.
struct NoRepaintOnMove<'a>(eframe::EframeWinitApplication<'a>);

impl winit::application::ApplicationHandler<eframe::UserEvent> for NoRepaintOnMove<'_> {
    fn new_events(&mut self, el: &ActiveEventLoop, cause: winit::event::StartCause) {
        self.0.new_events(el, cause);
    }

    fn resumed(&mut self, el: &ActiveEventLoop) {
        self.0.resumed(el);
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: eframe::UserEvent) {
        self.0.user_event(el, event);
    }

    fn window_event(
        &mut self,
        el: &ActiveEventLoop,
        id: winit::window::WindowId,
        event: winit::event::WindowEvent,
    ) {
        if !matches!(event, winit::event::WindowEvent::Moved(_)) {
            self.0.window_event(el, id, event);
        }
    }

    fn device_event(
        &mut self,
        el: &ActiveEventLoop,
        id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        self.0.device_event(el, id, event);
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        self.0.about_to_wait(el);
    }

    fn suspended(&mut self, el: &ActiveEventLoop) {
        self.0.suspended(el);
    }

    fn exiting(&mut self, el: &ActiveEventLoop) {
        self.0.exiting(el);
    }

    fn memory_warning(&mut self, el: &ActiveEventLoop) {
        self.0.memory_warning(el);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Jobs,
    Skip,
    Schedule,
    Restore,
    Map,
    Clean,
    Log,
}

/// Result of a background operation, handed back to the UI thread.
pub enum Done {
    Message(Result<String, String>),
    Snapshots(PathBuf, Result<Vec<(String, Snapshot)>, String>),
    Map(Box<Node>),
    Log(Result<String, String>),
    CleanPreview(Box<btu_clean::Preview>),
    CleanReport(btu_clean::Report),
    Types(TypesFor, Vec<TypeStat>),
}

/// Where a file-type count goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TypesFor {
    Job,
    Shared,
}

/// One background operation at a time, so the window never freezes.
pub struct Task {
    pub title: String,
    pub status: Arc<Mutex<String>>,
    done: Arc<Mutex<Option<Done>>>,
    pub cancel: Arc<AtomicBool>,
    pub scan: Option<Arc<ScanProgress>>,
    started: Instant,
}

type Agent = (Arc<AtomicBool>, Arc<Mutex<Vec<String>>>);

pub struct App {
    store: Store,
    tab: Tab,
    cfg: Config,
    state: State,
    cfg_error: Option<String>,
    loaded: Instant,
    task: Option<Task>,
    toast: Option<(String, bool, Instant)>,
    editor: Option<editor::Editor>,
    picker: Option<picker::Picker>,
    restore: restore::View,
    map: map::View,
    clean: clean::View,
    log_repo: String,
    log_text: String,
    drives: Vec<drives::Drive>,
    /// Background agent run by this window: stop flag and recent lines.
    agent: Option<Agent>,
    /// Control API, when started with `--api`.
    api: Option<api::Server>,
    perf: Perf,
    /// Files and folders dropped on the window this frame (from Explorer,
    /// or the API's `drop_files`).
    drops: Vec<String>,
    /// The shared skip list tab.
    shared: skiplist::View,
}

/// How expensive drawing is, for the control API.
#[derive(Default)]
struct Perf {
    /// GPU adapter wgpu picked (a software one makes every frame slow).
    renderer: String,
    /// Our own UI code in the last frame.
    ui_ms: f32,
    /// The renderer's cost for the previous frame. With wgpu this is
    /// eframe's CPU figure, which leaves out the GPU (or software
    /// rasterizer) and can be far below the real cost; with our software
    /// renderer it is the whole frame, drawing and showing included.
    frame_ms: f32,
    frames: u64,
    /// `bench_frames`: frames still to draw back to back.
    bench_left: u32,
    bench_last: Option<Instant>,
    /// Wall-clock time from one frame to the next, painting included:
    /// what each step of dragging a window inside ours costs.
    bench_ms: Vec<f32>,
}

impl Perf {
    /// Median, 90th percentile and worst of the last `bench_frames` run.
    pub fn bench_summary(&self) -> Option<[f32; 3]> {
        if self.bench_left > 0 || self.bench_ms.is_empty() {
            return None;
        }
        let mut v = self.bench_ms.clone();
        v.sort_by(f32::total_cmp);
        let at = |q: f32| v[((v.len() - 1) as f32 * q) as usize];
        Some([at(0.5), at(0.9), v[v.len() - 1]])
    }
}

impl App {
    fn new(store: Store, ctx: &egui::Context, api: bool) -> App {
        ctx.set_pixels_per_point(ctx.pixels_per_point().max(1.0));
        style::install(ctx);
        let mut app = App {
            store,
            tab: Tab::Dashboard,
            cfg: Config::default(),
            state: State::default(),
            cfg_error: None,
            loaded: Instant::now(),
            task: None,
            toast: None,
            editor: None,
            picker: None,
            restore: restore::View::default(),
            map: map::View::default(),
            clean: clean::View::default(),
            log_repo: String::new(),
            log_text: String::new(),
            drives: drives::list(),
            agent: None,
            api: None,
            perf: Perf::default(),
            drops: Vec::new(),
            shared: skiplist::View::default(),
        };
        app.reload();
        if api {
            match api::start(&app.store.dir(), ctx) {
                Ok(s) => app.api = Some(s),
                Err(e) => app.toast(e, false),
            }
        }
        if let Some(j) = app
            .cfg
            .jobs
            .iter()
            .find(|j| j.kind == btu_jobs::Kind::Versioned)
        {
            app.restore.repo = j.destination.clone();
            app.log_repo = j.destination.clone();
        }
        app
    }

    fn reload(&mut self) {
        match self.store.load() {
            Ok(c) => {
                self.cfg = c;
                self.cfg_error = None;
            }
            Err(e) => self.cfg_error = Some(e),
        }
        self.state = self.store.load_state();
        self.loaded = Instant::now();
    }

    fn toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.toast = Some((msg.into(), ok, Instant::now()));
    }

    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    /// Run `work` on a background thread. It gets a status setter and a
    /// cancel flag, and returns what the UI should do with the result.
    pub fn spawn(
        &mut self,
        ctx: &egui::Context,
        title: impl Into<String>,
        scan: Option<Arc<ScanProgress>>,
        work: impl FnOnce(&dyn Fn(String), &AtomicBool) -> Done + Send + 'static,
    ) {
        if self.task.is_some() {
            self.toast(
                "Something is already running; wait for it to finish.",
                false,
            );
            return;
        }
        let status = Arc::new(Mutex::new(String::new()));
        let done = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let (s2, d2, c2, ctx2) = (status.clone(), done.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let last = Mutex::new(Instant::now() - Duration::from_secs(1));
            let set = |m: String| {
                let mut l = last.lock().expect("status lock");
                if l.elapsed() >= Duration::from_millis(100) {
                    *l = Instant::now();
                    *s2.lock().expect("status lock") = m;
                    ctx2.request_repaint();
                }
            };
            let r = work(&set, &c2);
            *d2.lock().expect("done lock") = Some(r);
            ctx2.request_repaint();
        });
        self.task = Some(Task {
            title: title.into(),
            status,
            done,
            cancel,
            scan,
            started: Instant::now(),
        });
    }

    fn poll_task(&mut self) {
        let finished = self
            .task
            .as_ref()
            .and_then(|t| t.done.lock().expect("done lock").take());
        let Some(done) = finished else { return };
        self.task = None;
        match done {
            Done::Message(Ok(m)) => self.toast(m, true),
            Done::Message(Err(m)) => self.toast(m, false),
            Done::Snapshots(repo, r) => match r {
                Ok(s) => self.restore.set_snapshots(repo, s),
                Err(e) => self.toast(e, false),
            },
            Done::Map(node) => self.map.set(*node),
            Done::Log(Ok(t)) => self.log_text = t,
            Done::Log(Err(e)) => self.toast(e, false),
            Done::CleanPreview(p) => self.clean.set_preview(*p),
            Done::CleanReport(r) => {
                self.toast(r.summary(), r.failed.is_empty());
                self.clean.report = Some(r);
                self.drives = drives::list();
            }
            Done::Types(TypesFor::Job, found) => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.found = Some(found);
                }
            }
            Done::Types(TypesFor::Shared, found) => self.shared.found = Some(found),
        }
        self.reload();
    }

    fn run_jobs(&mut self, ctx: &egui::Context, jobs: Vec<Job>) {
        if jobs.is_empty() {
            return;
        }
        let store = self.store.clone();
        let title = if jobs.len() == 1 {
            format!("Running '{}'", jobs[0].name)
        } else {
            format!("Running {} jobs", jobs.len())
        };
        self.spawn(ctx, title, None, move |set, cancel| {
            let mut lines = Vec::new();
            let mut all_ok = true;
            for j in &jobs {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let rec = runner::run_job(&store, j, &mut |m| set(format!("{}: {m}", j.name)));
                // Missing files are worth a red toast even though the run
                // itself counts as ok.
                all_ok &= rec.ok && rec.unreadable == 0;
                lines.push(format!(
                    "{} '{}': {}",
                    if !rec.ok {
                        "FAILED"
                    } else if rec.unreadable > 0 {
                        "INCOMPLETE"
                    } else {
                        "OK"
                    },
                    j.name,
                    rec.summary
                ));
            }
            let text = lines.join("\n");
            Done::Message(if all_ok { Ok(text) } else { Err(text) })
        });
    }
}

/// Green/amber/red, as text and colour, for one job.
fn job_health(job: &Job, state: &State, now: u64) -> (Color32, String) {
    let last = state.last.get(&job.name);
    let ok = state.last_ok.get(&job.name);
    if !job.enabled {
        return (Color32::GRAY, "Off".into());
    }
    if let Some(r) = last
        && !r.ok
    {
        return (RED, format!("Last run failed {}", time::ago(r.finished, now)));
    }
    let Some(ok) = ok else {
        return (AMBER, "Never run".into());
    };
    // Overdue once more runs were due since the last good one than a busy
    // or sleeping PC explains.
    let allowed = match job.schedule {
        Schedule::Manual => usize::MAX,
        Schedule::Every { .. } => 3,
        _ => 2,
    };
    let missed = if allowed == usize::MAX {
        0
    } else {
        job.schedule.runs_between(ok.finished + 1, now).len()
    };
    let text = format!("Last good run {}", time::ago(ok.finished, now));
    if missed >= allowed {
        return (AMBER, format!("Overdue: {text}"));
    }
    match last {
        Some(r) if r.unreadable > 0 => (
            AMBER,
            format!(
                "{text}, but {} {} could not be backed up",
                r.unreadable,
                if r.unreadable == 1 { "file" } else { "files" }
            ),
        ),
        _ => (GREEN, text),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.frame(ui, frame.info().cpu_usage.unwrap_or(0.0) * 1000.0);
    }

    fn on_exit(&mut self) {
        if let Some((stop, _)) = &self.agent {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

impl App {
    /// One frame, for either renderer. `frame_ms` is what the previous
    /// frame cost the renderer, for the control API.
    fn frame(&mut self, ui: &mut egui::Ui, frame_ms: f32) {
        let t0 = Instant::now();
        self.perf.frame_ms = frame_ms;
        self.perf.frames += 1;
        if self.perf.bench_left > 0 {
            let now = Instant::now();
            if let Some(last) = self.perf.bench_last {
                self.perf
                    .bench_ms
                    .push((now - last).as_secs_f32() * 1000.0);
            }
            self.perf.bench_last = Some(now);
            self.perf.bench_left -= 1;
            ui.ctx().request_repaint();
        }
        self.draw(ui);
        self.perf.ui_ms = t0.elapsed().as_secs_f32() * 1000.0;
    }

    /// `bench_frames` is running: frames should follow each other at once.
    fn benching(&self) -> bool {
        self.perf.bench_left > 0
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll_task();
        api::poll(self, &ctx);
        if self.task.is_none() && self.loaded.elapsed() > Duration::from_secs(10) {
            self.reload();
        }
        // Keep "x minutes ago" and the agent fresh.
        ctx.request_repaint_after(Duration::from_secs(if self.task.is_some() { 1 } else { 5 }));

        let dropped: Vec<String> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_string_lossy().into_owned())
                .filter(|p| !p.is_empty())
                .collect()
        });
        self.drops.extend(dropped);

        self.nav(ui);

        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(t) = &self.task {
                    busy_marker(ui);
                    let s = t.status.lock().expect("status lock").clone();
                    ui.label(format!("{} ({}s)", t.title, t.started.elapsed().as_secs()));
                    ui.weak(s);
                    if ui.button("Cancel").clicked() {
                        t.cancel.store(true, Ordering::Relaxed);
                        if let Some(sp) = &t.scan {
                            sp.cancel.store(true, Ordering::Relaxed);
                        }
                    }
                } else if let Some((msg, ok, at)) = &self.toast {
                    let color = if *ok {
                        Color32::from_rgb(70, 170, 90)
                    } else {
                        Color32::from_rgb(220, 70, 60)
                    };
                    let first = msg.lines().next().unwrap_or_default().to_string();
                    let r = ui.colored_label(color, first);
                    if msg.lines().count() > 1 {
                        r.on_hover_text(msg.clone());
                    }
                    if at.elapsed() > Duration::from_secs(60) {
                        self.toast = None;
                    }
                } else {
                    ui.weak(format!("Jobs: {}", self.store.config_path.display()));
                }
            });
        });

        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Dashboard => self.dashboard(ui, &ctx),
            Tab::Jobs => editor::show(self, ui, &ctx),
            Tab::Skip => skiplist::show(self, ui, &ctx),
            Tab::Schedule => calendar::show(self, ui, &ctx),
            Tab::Restore => restore::show(self, ui, &ctx),
            Tab::Map => map::show(self, ui, &ctx),
            Tab::Clean => clean::show(self, ui, &ctx),
            Tab::Log => self.log_tab(ui, &ctx),
        });
        // Drops only count on the tab they were made on.
        self.drops.clear();
    }

    /// The menu down the left side, with the scheduler switch at the bottom.
    fn nav(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("nav")
            .exact_size(200.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(style::NAV)
                    .inner_margin(Margin::symmetric(10, 12)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(icon::SHIELD).size(22.0).color(ACCENT));
                    ui.label(
                        RichText::new("BackThatUp")
                            .family(style::semibold())
                            .size(18.0),
                    );
                });
                ui.add_space(16.0);
                for (t, ic, label) in [
                    (Tab::Dashboard, icon::HOME, "Home"),
                    (Tab::Jobs, icon::LIBRARY, "Jobs"),
                    (Tab::Skip, icon::BLOCK, "Skip list"),
                    (Tab::Schedule, icon::CALENDAR, "Schedule"),
                    (Tab::Restore, icon::HISTORY, "Restore"),
                    (Tab::Map, icon::LAYERS, "PC map"),
                    (Tab::Clean, icon::BROOM, "Cleanup"),
                    (Tab::Log, icon::LIST, "Log"),
                ] {
                    if nav_item(ui, self.tab == t, ic, label).clicked() {
                        self.tab = t;
                    }
                }
                ui.add_space((ui.available_height() - 86.0).max(8.0));
                {
                    let mut on = self.agent.is_some();
                    egui::Frame::new()
                        .fill(if on { Color32::from_rgb(24, 52, 36) } else { SURFACE })
                        .corner_radius(10)
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                style::dot(ui, if on { GREEN } else { Color32::GRAY }, 5.0);
                                ui.label(
                                    RichText::new(if on { "Scheduler on" } else { "Scheduler off" })
                                        .family(style::semibold()),
                                );
                            });
                            ui.horizontal(|ui| {
                                if style::switch(ui, &mut on).changed() {
                                    self.set_agent(on);
                                }
                                ui.label(RichText::new("Run on schedule").size(12.5).color(MUTED));
                            });
                        });
                }
            });
    }

    fn dashboard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let now = now_secs();
        if let Some(e) = &self.cfg_error {
            ui.colored_label(RED, style::label(icon::ERROR, &format!("Can't read jobs: {e}")));
        }

        // Overall health banner.
        let healths: Vec<_> = self
            .cfg
            .jobs
            .iter()
            .filter(|j| j.enabled)
            .map(|j| job_health(j, &self.state, now))
            .collect();
        let red = healths.iter().filter(|h| h.0 == RED).count();
        let amber = healths.iter().filter(|h| h.0 == AMBER).count();
        let newest = self.state.last_ok.values().map(|r| r.finished).max();
        let (color, ic, headline) = if self.cfg.jobs.is_empty() {
            (Color32::GRAY, icon::INFO, "No backups set up yet".to_string())
        } else if red > 0 {
            (RED, icon::ERROR, format!("{red} {} failed", if red == 1 { "job" } else { "jobs" }))
        } else if amber > 0 {
            (
                AMBER,
                icon::WARNING,
                format!("{amber} {} a look", if amber == 1 { "job needs" } else { "jobs need" }),
            )
        } else {
            (GREEN, icon::DONE, "All backups OK".to_string())
        };
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(color.gamma_multiply(0.16))
            .stroke(Stroke::new(1.0, color.gamma_multiply(0.6)))
            .corner_radius(12)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(ic).size(34.0).color(color));
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(headline).size(22.0).family(style::semibold()));
                        ui.label(RichText::new(match newest {
                            Some(t) => format!(
                                "Last backup {} ({})",
                                time::ago(t, now),
                                time::format(t)
                            ),
                            None => "No backup has finished yet".into(),
                        }).color(MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let enabled: Vec<Job> =
                            self.cfg.jobs.iter().filter(|j| j.enabled).cloned().collect();
                        if style::primary(
                            ui,
                            !self.busy() && !enabled.is_empty(),
                            icon::PLAY,
                            "Run all now",
                        )
                        .clicked()
                        {
                            self.run_jobs(ctx, enabled);
                        }
                        if style::button(ui, icon::ADD, "New job").clicked() {
                            editor::open(self, None);
                        }
                    });
                });
            });
        ui.add_space(10.0);

        // Drives and the scheduler's latest activity beside the jobs.
        egui::Panel::right("dash_side")
            .default_size(420.0)
            .min_size(320.0)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    style::title(ui, icon::DRIVE, "Drives");
                    if style::icon_button(ui, icon::REFRESH, "Refresh").clicked() {
                        self.drives = drives::list();
                    }
                });
                for d in &self.drives {
                    let (Some(total), Some(free)) = (d.total, d.free) else {
                        continue;
                    };
                    if total == 0 {
                        continue;
                    }
                    let used = 1.0 - free as f32 / total as f32;
                    style::card(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::DRIVE).size(18.0).color(ACCENT));
                            ui.label(RichText::new(&d.root).family(style::semibold()));
                            ui.label(
                                RichText::new(format!(
                                    "{} {}",
                                    if d.label.is_empty() { d.kind.as_str() } else { &d.label },
                                    d.filesystem
                                ))
                                .color(MUTED),
                            );
                        });
                        style::bar(
                            ui,
                            ui.available_width(),
                            used,
                            if used > 0.9 { RED } else { ACCENT },
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} free of {}",
                                human_bytes(free),
                                human_bytes(total)
                            ))
                            .size(12.5)
                            .color(MUTED),
                        );
                    });
                    ui.add_space(6.0);
                }
                if let Some((_, lines)) = &self.agent {
                    ui.add_space(10.0);
                    style::title(ui, icon::TIMER, "Scheduler");
                    for l in lines.lock().expect("agent log").iter().rev().take(20) {
                        ui.label(RichText::new(l).size(12.5).color(MUTED));
                    }
                }
            });

        let mut run = None;
        let mut edit = None;
        let mut toggle = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (i, job) in self.cfg.jobs.iter().enumerate() {
                let (color, text) = job_health(job, &self.state, now);
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        style::dot(ui, color, 6.0);
                        ui.label(RichText::new(&job.name).size(17.0).family(style::semibold()));
                        let (kic, kword) = match job.kind {
                            btu_jobs::Kind::Versioned => (icon::LIBRARY, "Keeps versions"),
                            btu_jobs::Kind::Mirror => (icon::COPY, "Exact copy"),
                            btu_jobs::Kind::Sync => (icon::SYNC, "Two-way sync"),
                        };
                        style::badge(ui, &style::label(kic, kword), MUTED, style::SURFACE2);
                        style::badge(
                            ui,
                            &style::label(icon::CALENDAR, &job.schedule.describe()),
                            MUTED,
                            style::SURFACE2,
                        );
                        if job.watch {
                            style::badge(ui, &style::label(icon::EYE, "On change"), MUTED, style::SURFACE2);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if style::primary(ui, self.task.is_none(), icon::PLAY, "Run now").clicked() {
                                run = Some(i);
                            }
                            if style::button(ui, icon::EDIT, "Edit").clicked() {
                                edit = Some(i);
                            }
                            let mut on = job.enabled;
                            if style::switch(ui, &mut on).on_hover_text(if on { "On" } else { "Off" }).changed() {
                                toggle = Some(i);
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(icon::FOLDER).color(AMBER));
                        ui.label(job.sources.join(", "));
                        ui.label(RichText::new(icon::FORWARD).color(MUTED));
                        ui.label(RichText::new(icon::DRIVE).color(ACCENT));
                        ui.label(&job.destination);
                        let n = job.skip.len() + job.skip_types.len() + job.exclude.len();
                        if n > 0 {
                            style::badge(
                                ui,
                                &style::label(icon::BLOCK, &format!("{n} skipped")),
                                MUTED,
                                style::SURFACE2,
                            );
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&text).color(color));
                        if let Some(t) = btu_jobs::next_run(job, &self.state, now) {
                            ui.label(RichText::new("·").color(MUTED));
                            ui.label(
                                RichText::new(style::label(
                                    icon::CLOCK,
                                    &schedule::next_words(t, now),
                                ))
                                .color(MUTED),
                            );
                        }
                    });
                    if let Some(r) = self.state.last.get(&job.name) {
                        // The summary names the unreadable files itself.
                        ui.add(egui::Label::new(RichText::new(&r.summary).size(12.5).color(MUTED)).truncate());
                    }
                });
                ui.add_space(8.0);
            }
        });

        if let Some(i) = run {
            let j = self.cfg.jobs[i].clone();
            self.run_jobs(ctx, vec![j]);
        }
        if let Some(i) = edit {
            let name = self.cfg.jobs[i].name.clone();
            editor::open(self, Some(&name));
        }
        if let Some(i) = toggle {
            self.cfg.jobs[i].enabled = !self.cfg.jobs[i].enabled;
            if let Err(e) = self.store.save(&self.cfg) {
                self.toast(e, false);
            }
        }
    }

    /// Start or stop the in-window agent (scheduled and watched jobs).
    pub fn set_agent(&mut self, on: bool) {
        if on && self.agent.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            let lines = Arc::new(Mutex::new(Vec::new()));
            let (st, ln, store) = (stop.clone(), lines.clone(), self.store.clone());
            std::thread::spawn(move || {
                runner::agent(&store, &st, &mut |m| {
                    let mut l = ln.lock().expect("agent log");
                    l.push(format!("{}  {m}", time::format(now_secs())));
                    let n = l.len();
                    if n > 200 {
                        l.drain(..n - 200);
                    }
                })
            });
            self.agent = Some((stop, lines));
        } else if !on && let Some((stop, _)) = self.agent.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn log_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label("Backup destination:");
            ui.add(egui::TextEdit::singleline(&mut self.log_repo).desired_width(400.0));
            picker::button(&mut self.picker, ui, PickTarget::LogRepo, &self.log_repo);
            if ui
                .add_enabled(!self.busy(), egui::Button::new("Show"))
                .clicked()
            {
                let repo = PathBuf::from(&self.log_repo);
                self.spawn(ctx, "Reading log", None, move |_, _| {
                    Done::Log(read_log(&repo))
                });
            }
        });
        if let Some(p) = picker::inline(&mut self.picker, ui, PickTarget::LogRepo) {
            self.log_repo = p;
        }
        let repos: Vec<String> = self
            .cfg
            .jobs
            .iter()
            .filter(|j| j.kind == btu_jobs::Kind::Versioned)
            .map(|j| j.destination.clone())
            .collect();
        if !repos.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.weak("From jobs:");
                for r in repos {
                    if ui.small_button(&r).clicked() {
                        self.log_repo = r;
                    }
                }
            });
        }
        ui.separator();
        if let Some((_, lines)) = &self.agent {
            ui.collapsing("Agent activity (this window)", |ui| {
                for l in lines.lock().expect("agent log").iter().rev().take(50) {
                    ui.monospace(l);
                }
            });
        }
        egui::ScrollArea::both()
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.log_text.as_str())
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY),
                );
            });
    }
}

fn read_log(repo: &std::path::Path) -> Result<String, String> {
    let dir = repo.join("logs");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    files.sort();
    let mut text = String::new();
    for f in files.iter().rev().take(3).rev() {
        text.push_str(&std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?);
    }
    Ok(text)
}

/// "Working" indicator: a ring of dots that steps 4 times a second.
///
/// egui's `Spinner` asks for a new frame every frame. With no vsync (our
/// software renderer) that redrew the window ~500 times a second during a
/// backup and doubled the CPU the backup used.
pub fn busy_marker(ui: &mut egui::Ui) {
    const STEP: Duration = Duration::from_millis(250);
    let size = ui.text_style_height(&egui::TextStyle::Body);
    let (r, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let step = (ui.input(|i| i.time) / STEP.as_secs_f64()) as usize % 8;
    let color = ui.visuals().strong_text_color();
    for k in 0..8 {
        let a = k as f32 * std::f32::consts::TAU / 8.0;
        let p = r.center() + egui::vec2(a.cos(), a.sin()) * size * 0.36;
        let lit = (step + 8 - k) % 8;
        ui.painter()
            .circle_filled(p, size * 0.09, color.gamma_multiply(1.0 - lit as f32 / 9.0));
    }
    ui.ctx().request_repaint_after(STEP);
}

/// A filled circle, for status colours.
pub fn dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    style::dot(ui, color, radius);
}

/// One entry in the menu on the left.
fn nav_item(ui: &mut egui::Ui, selected: bool, ic: &str, text: &str) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 38.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 8, ACCENT_BG);
        p.rect_filled(
            egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 9.0), egui::vec2(3.0, 20.0)),
            2,
            ACCENT,
        );
    } else if r.hovered() {
        p.rect_filled(rect, 8, SURFACE);
    }
    let fg = if selected { Color32::WHITE } else { style::TEXT };
    p.text(
        rect.left_center() + egui::vec2(14.0, 0.0),
        egui::Align2::LEFT_CENTER,
        ic,
        egui::FontId::proportional(17.0),
        if selected { Color32::WHITE } else { MUTED },
    );
    p.text(
        rect.left_center() + egui::vec2(42.0, 0.0),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::new(15.0, if selected { style::semibold() } else { egui::FontFamily::Proportional }),
        fg,
    );
    r
}

//! The window: dashboard, jobs, restore, PC map, cleanup and log, drawn with
//! egui inside the same executable as the command line.

mod api;
mod clean;
mod editor;
mod files;
mod map;
mod picker;
mod raster;
mod restore;
mod soft;
mod treemap;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btu_core::Snapshot;
use btu_core::time;
use btu_jobs::{Config, Job, Schedule, State, Store, runner};
use btu_scan::map::{Node, ScanProgress};
use btu_scan::{drives, human_bytes};
use eframe::egui::{self, Color32, RichText};
use winit::event_loop::ActiveEventLoop;

pub use picker::Target as PickTarget;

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
        return (Color32::GRAY, "disabled".into());
    }
    if let Some(r) = last
        && !r.ok
    {
        return (
            Color32::from_rgb(220, 70, 60),
            format!("last run failed {}", time::ago(r.finished, now)),
        );
    }
    let Some(ok) = ok else {
        return (Color32::from_rgb(230, 170, 40), "never run".into());
    };
    let allowed = match &job.schedule {
        Schedule::Manual => None,
        Schedule::Every { minutes } => Some(*minutes as u64 * 60 * 3),
        Schedule::Daily { .. } => Some(2 * 86_400 + 3600),
        Schedule::Weekly { .. } => Some(8 * 86_400),
    };
    let age = now.saturating_sub(ok.finished);
    let text = format!("last good run {}", time::ago(ok.finished, now));
    match allowed {
        Some(a) if age > a => (Color32::from_rgb(230, 170, 40), format!("overdue: {text}")),
        _ => match last {
            Some(r) if r.unreadable > 0 => (
                Color32::from_rgb(230, 170, 40),
                format!(
                    "{text}, but {} {} could not be backed up",
                    r.unreadable,
                    if r.unreadable == 1 { "file" } else { "files" }
                ),
            ),
            _ => (Color32::from_rgb(70, 170, 90), text),
        },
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

        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new("BackThatUp").strong());
                ui.add_space(16.0);
                for (t, label) in [
                    (Tab::Dashboard, "Dashboard"),
                    (Tab::Jobs, "Jobs"),
                    (Tab::Restore, "Restore"),
                    (Tab::Map, "PC map"),
                    (Tab::Clean, "Cleanup"),
                    (Tab::Log, "Log"),
                ] {
                    if ui.selectable_label(self.tab == t, label).clicked() {
                        self.tab = t;
                    }
                }
            });
            ui.add_space(4.0);
        });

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
            Tab::Restore => restore::show(self, ui, &ctx),
            Tab::Map => map::show(self, ui, &ctx),
            Tab::Clean => clean::show(self, ui, &ctx),
            Tab::Log => self.log_tab(ui, &ctx),
        });
    }

    fn dashboard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let now = now_secs();
        if let Some(e) = &self.cfg_error {
            ui.colored_label(
                Color32::from_rgb(220, 70, 60),
                format!("Can't read jobs: {e}"),
            );
        }

        // Overall health banner.
        let healths: Vec<_> = self
            .cfg
            .jobs
            .iter()
            .filter(|j| j.enabled)
            .map(|j| job_health(j, &self.state, now))
            .collect();
        let red = healths
            .iter()
            .filter(|h| h.0 == Color32::from_rgb(220, 70, 60))
            .count();
        let amber = healths
            .iter()
            .filter(|h| h.0 == Color32::from_rgb(230, 170, 40))
            .count();
        let newest = self.state.last_ok.values().map(|r| r.finished).max();
        let (color, headline) = if self.cfg.jobs.is_empty() {
            (Color32::GRAY, "No backups set up yet".to_string())
        } else if red > 0 {
            (
                Color32::from_rgb(220, 70, 60),
                format!("{red} job(s) failed"),
            )
        } else if amber > 0 {
            (
                Color32::from_rgb(230, 170, 40),
                format!("{amber} job(s) need attention"),
            )
        } else {
            (Color32::from_rgb(70, 170, 90), "All backups OK".to_string())
        };
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                dot(ui, color, 11.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(headline).size(20.0).strong());
                    ui.label(match newest {
                        Some(t) => {
                            format!("Last backup {} ({})", time::ago(t, now), time::format(t))
                        }
                        None => "No backup has finished yet".into(),
                    });
                });
            });
        });
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            if ui.button("+ New job").clicked() {
                editor::open(self, None);
            }
            let enabled: Vec<Job> = self
                .cfg
                .jobs
                .iter()
                .filter(|j| j.enabled)
                .cloned()
                .collect();
            if ui
                .add_enabled(
                    !self.busy() && !enabled.is_empty(),
                    egui::Button::new("Run all now"),
                )
                .clicked()
            {
                self.run_jobs(ctx, enabled);
            }
            ui.separator();
            let mut agent_on = self.agent.is_some();
            if ui
                .checkbox(
                    &mut agent_on,
                    "Run scheduled and watched jobs while this window is open",
                )
                .changed()
            {
                self.set_agent(agent_on);
            }
        });
        if let Some((_, lines)) = &self.agent
            && let Some(l) = lines.lock().expect("agent log").last()
        {
            ui.weak(format!("Agent: {l}"));
        }
        ui.add_space(8.0);

        // Drives and the agent's latest activity beside the jobs.
        egui::Panel::right("dash_side")
            .default_size(460.0)
            .min_size(320.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Drives");
                    if ui.small_button("Refresh").clicked() {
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
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&d.root).monospace().strong());
                        ui.add(
                            egui::ProgressBar::new(used)
                                .desired_width(220.0)
                                .text(format!(
                                    "{} free of {}",
                                    human_bytes(free),
                                    human_bytes(total)
                                ))
                                .fill(if used > 0.9 {
                                    Color32::from_rgb(200, 80, 60)
                                } else {
                                    Color32::from_rgb(70, 110, 170)
                                }),
                        );
                        ui.weak(format!("{} {} {}", d.kind.as_str(), d.filesystem, d.label));
                    });
                }
                if let Some((_, lines)) = &self.agent {
                    ui.add_space(12.0);
                    ui.heading("Agent activity");
                    for l in lines.lock().expect("agent log").iter().rev().take(20) {
                        ui.weak(l);
                    }
                }
            });

        let mut run = None;
        let mut edit = None;
        let mut toggle = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (i, job) in self.cfg.jobs.iter().enumerate() {
                let (color, text) = job_health(job, &self.state, now);
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        dot(ui, color, 7.0);
                        ui.label(RichText::new(&job.name).size(16.0).strong());
                        ui.weak(format!(
                            "{}  |  {}{}",
                            job.kind.as_str(),
                            job.schedule,
                            if job.watch { " + on change" } else { "" }
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(if job.enabled { "Disable" } else { "Enable" })
                                .clicked()
                            {
                                toggle = Some(i);
                            }
                            if ui.button("Edit").clicked() {
                                edit = Some(i);
                            }
                            if ui
                                .add_enabled(!self.task.is_some(), egui::Button::new("Run now"))
                                .clicked()
                            {
                                run = Some(i);
                            }
                        });
                    });
                    ui.label(format!(
                        "{}{}  ->  {}",
                        job.sources.join(", "),
                        match (job.skip.len(), job.skip_types.len()) {
                            (0, 0) => String::new(),
                            (n, 0) => format!("  ({n} left out)"),
                            (0, _) => format!("  (without {})", job.skip_types.join(" ")),
                            (n, _) => format!(
                                "  ({n} left out, without {})",
                                job.skip_types.join(" ")
                            ),
                        },
                        job.destination
                    ));
                    ui.colored_label(color, text);
                    if let Some(r) = self.state.last.get(&job.name) {
                        // The summary names the unreadable files itself.
                        ui.weak(&r.summary);
                    }
                });
                ui.add_space(4.0);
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

/// A filled circle, for status colours (the built-in fonts have no bullet).
pub fn dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (r, _) = ui.allocate_exact_size(
        egui::vec2(radius * 2.0 + 4.0, radius * 2.0),
        egui::Sense::hover(),
    );
    ui.painter().circle_filled(r.center(), radius, color);
}

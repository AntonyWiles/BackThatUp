//! The window: egui drawn on the CPU (`raster.rs`) and shown with
//! softbuffer. This is the only renderer; no GPU is used.
//!
//! It began as the fallback for machines without a GPU, where wgpu fell
//! back to Microsoft's software rasterizer (WARP): measured on the test VM
//! over Remote Desktop that took 50-95 ms per frame with ~10 cores busy.
//! Drawing egui's few thousand triangles ourselves and handing Windows a
//! finished bitmap is far cheaper, and needs no graphics driver at all.
//!
//! Each frame draws and shows only the part that changed since the last
//! one, and frames come at most 60 times a second, pointer moves included:
//! moving the mouse over the window redrew all of it ~170 times a second,
//! nearly two cores' worth.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::epaint::ClippedPrimitive;
use egui::{self, ViewportCommand, ViewportId, ViewportInfo};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use super::raster::{self, Area, Canvas, Textures};
use super::App;
use crate::settings::WindowPlace;

type MakeApp = Box<dyn FnOnce(&egui::Context) -> App>;
type SavePlace = Box<dyn FnOnce(WindowPlace)>;

/// Run the window with the software renderer until it is closed. It opens
/// where `place` says (when that is still on a screen) and hands its place
/// to `save` when it closes. With `fill` (the recovery window) it is
/// maximized on the whole screen, however small.
pub fn run(fill: bool, make_app: MakeApp, place: Option<WindowPlace>, save: SavePlace) -> Result<(), String> {
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    let mut soft = Soft {
        make_app: Some(make_app),
        app: None,
        ctx: egui::Context::default(),
        proxy: event_loop.create_proxy(),
        win: None,
        info: ViewportInfo::default(),
        textures: Textures::default(),
        canvas: Canvas::default(),
        drawn: Vec::new(),
        drawn_with: (egui::Color32::TRANSPARENT, 0.0),
        redraw_all: true,
        last_paint: None,
        opened: None,
        next_paint: None,
        frame_ms: 0.0,
        threads: std::thread::available_parallelism().map_or(1, |n| n.get().min(8)),
        error: None,
        place,
        normal: None,
        save: Some(save),
        fill,
        elevated: crate::elevate::is_elevated(),
        ctrl: false,
    };
    event_loop.run_app(&mut soft).map_err(|e| e.to_string())?;
    soft.error.map_or(Ok(()), Err)
}

/// Shortest time from one frame to the next that egui asked for itself.
const MIN_FRAME: Duration = Duration::from_micros(16_667);

/// For this long after the window opens, frames are not held to
/// `MIN_FRAME`: the window fills in over a few dozen frames as the
/// session's tabs, folder lists and icons come in, and holding each of
/// them back a 60th of a second made it visibly slower to fill in.
const SETTLE: Duration = Duration::from_secs(1);

/// Sent from any thread when egui wants a repaint at `0`.
struct Wake(Instant);

struct Win {
    window: Arc<Window>,
    /// Its HWND, for asking Windows what it wants painted.
    hwnd: isize,
    state: egui_winit::State,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
}

struct Soft {
    make_app: Option<MakeApp>,
    app: Option<App>,
    ctx: egui::Context,
    proxy: EventLoopProxy<Wake>,
    win: Option<Win>,
    info: ViewportInfo,
    textures: Textures,
    canvas: Canvas,
    /// What is on the canvas: the last frame's triangles, and the
    /// background and scale they were drawn with.
    drawn: Vec<ClippedPrimitive>,
    drawn_with: (egui::Color32, f32),
    /// Draw and show the whole window next frame, not just what changed:
    /// after something Windows may have painted over or thrown away.
    redraw_all: bool,
    /// When the last frame began.
    last_paint: Option<Instant>,
    /// When the window was opened (see `SETTLE`).
    opened: Option<Instant>,
    /// When egui last asked to be repainted (earliest wins).
    next_paint: Option<Instant>,
    /// Cost of the previous frame, for the control API.
    frame_ms: f32,
    threads: usize,
    error: Option<String>,
    /// Where to open, from the last time.
    place: Option<WindowPlace>,
    /// The window's last normal (not maximized or minimized) position and
    /// size, to remember when it closes.
    normal: Option<(PhysicalPosition<i32>, PhysicalSize<u32>)>,
    save: Option<SavePlace>,
    /// Maximized on the whole screen (recovery window).
    fill: bool,
    /// Running as administrator: drops come as WM_DROPFILES.
    elevated: bool,
    /// Ctrl is held (for spotting Ctrl+V; see `App::paste_key`).
    ctrl: bool,
}

/// Does the middle of `p` lie on one of the screens there are now?
fn on_screen(el: &ActiveEventLoop, p: &WindowPlace) -> bool {
    let (cx, cy) = (p.x + p.width as i32 / 2, p.y + p.height as i32 / 2);
    p.width >= 200
        && p.height >= 150
        && el.available_monitors().any(|m| {
            let (o, s) = (m.position(), m.size());
            cx >= o.x && cy >= o.y && cx < o.x + s.width as i32 && cy < o.y + s.height as i32
        })
}

/// First run: maximized on a 1920x1080 screen or smaller (the smallest the
/// window is laid out for); on a bigger one, most of it, centred.
fn first_place(el: &ActiveEventLoop) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>, bool)> {
    let m = el.primary_monitor().or_else(|| el.available_monitors().next())?;
    let scale = m.scale_factor();
    let (o, s) = (m.position(), m.size());
    let (lw, lh) = (s.width as f64 / scale, s.height as f64 / scale);
    let w = (lw * 0.82).clamp(super::MIN_SIZE[0] as f64, 2000.0).min(lw - 40.0);
    let h = (lh * 0.84).clamp(super::MIN_SIZE[1] as f64, 1200.0).min(lh - 120.0);
    let size = PhysicalSize::new((w * scale) as u32, (h * scale) as u32);
    // The title bar and taskbar take some height: centre a little high.
    let pos = PhysicalPosition::new(
        o.x + (s.width as i32 - size.width as i32) / 2,
        o.y + ((s.height as i32 - size.height as i32) / 2 - (24.0 * scale) as i32).max(0),
    );
    Some((pos, size, lw <= 1920.0 && lh <= 1080.0))
}

impl Soft {
    fn open(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let mut attrs = Window::default_attributes().with_title("BTU");
        if self.fill {
            attrs = attrs.with_maximized(true);
        } else {
            // Shown once the tab strip has taken over the title bar and the
            // window is in place (see below).
            attrs = attrs
                .with_min_inner_size(LogicalSize::new(super::MIN_SIZE[0], super::MIN_SIZE[1]))
                .with_visible(false);
        }
        let place = match self.place.filter(|p| on_screen(el, p)) {
            _ if self.fill => None,
            Some(p) => Some((
                PhysicalPosition::new(p.x, p.y),
                PhysicalSize::new(p.width, p.height),
                p.maximized,
            )),
            None => first_place(el),
        };
        match place {
            Some((pos, size, _)) => {
                attrs = attrs.with_position(pos).with_inner_size(size);
                self.normal = Some((pos, size));
            }
            None if self.fill => {}
            None => {
                attrs = attrs.with_inner_size(LogicalSize::new(
                    super::DEFAULT_SIZE[0],
                    super::DEFAULT_SIZE[1],
                ));
            }
        }
        // The icon build.rs put into the exe (resource 1), when it is there.
        let attrs = {
            use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
            use winit::window::Icon;
            attrs
                .with_window_icon(Icon::from_resource(1, None).ok())
                .with_taskbar_icon(Icon::from_resource(1, None).ok())
                // Elevated, Explorer can't OLE-drop on the window: use WM_DROPFILES.
                .with_drag_and_drop(!self.elevated)
        };
        let window = Arc::new(el.create_window(attrs).map_err(|e| e.to_string())?);
        self.opened = Some(Instant::now());
        let mut hwnd = 0;
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = window.window_handle()
                && let RawWindowHandle::Win32(w) = h.as_raw()
            {
                hwnd = w.hwnd.get();
                super::folder_dialog::set_owner(w.hwnd.get());
                btu_shell::set_owner(w.hwnd.get());
                let c = |c: egui::Color32| [c.r(), c.g(), c.b()];
                btu_shell::style_title_bar(w.hwnd.get(), c(super::style::NAV()), c(super::style::TEXT()));
                crate::elevate::map_pending(w.hwnd.get());
                if self.elevated {
                    super::dropfiles::accept(w.hwnd.get());
                }
                if !self.fill {
                    // The tab strip is the title bar. Sizes are the whole
                    // window's, frame included.
                    btu_shell::caption::install(w.hwnd.get());
                    if let Some((pos, size, _)) = place {
                        btu_shell::caption::place(w.hwnd.get(), pos.x, pos.y, size.width as i32, size.height as i32);
                    }
                }
            }
        }
        if !self.fill {
            if place.is_some_and(|p| p.2) {
                window.set_maximized(true);
            }
            window.set_visible(true);
        }
        let context = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| e.to_string())?;
        let state = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            el,
            Some(window.scale_factor() as f32),
            window.theme(),
            None,
        );
        let proxy = self.proxy.clone();
        self.ctx.set_request_repaint_callback(move |info| {
            let _ = proxy.send_event(Wake(Instant::now() + info.delay));
        });
        egui_winit::update_viewport_info(&mut self.info, &self.ctx, &window, true);
        if let Some(make) = self.make_app.take() {
            self.app = Some(make(&self.ctx));
        }
        window.request_redraw();
        self.win = Some(Win {
            window,
            hwnd,
            state,
            surface,
        });
        Ok(())
    }

    fn close(&mut self, el: &ActiveEventLoop) {
        if let Some(app) = self.app.as_mut() {
            app.on_exit();
        }
        if let (Some(win), Some((pos, size)), Some(save)) =
            (self.win.as_ref(), self.normal, self.save.take())
        {
            save(WindowPlace {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                maximized: win.window.is_maximized(),
            });
        }
        el.exit();
    }

    /// Remember the normal place: not while maximized or minimized.
    fn track(&mut self, pos: Option<PhysicalPosition<i32>>) {
        let Some(win) = self.win.as_ref() else { return };
        let w = &win.window;
        if w.is_maximized() || w.is_minimized() == Some(true) {
            return;
        }
        let Ok(p) = w.outer_position() else { return };
        let pos = pos.unwrap_or(p);
        // The whole window: with the tab strip as title bar, the inner size
        // doesn't say what size to open at.
        let size = if self.fill { w.inner_size() } else { w.outer_size() };
        if pos.x <= -30_000 || size.width == 0 || size.height == 0 {
            return;
        }
        self.normal = Some((pos, size));
    }

    fn paint(&mut self, el: &ActiveEventLoop) {
        let (Some(win), Some(app)) = (self.win.as_mut(), self.app.as_mut()) else {
            return;
        };
        let size = win.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return; // minimized
        };
        let t0 = Instant::now();
        self.last_paint = Some(t0);
        let settling = self.opened.is_some_and(|t| t.elapsed() < SETTLE);
        // `bench_frames` times whole frames.
        if app.benching() {
            self.redraw_all = true;
        }
        // What Windows itself wants painted (a WM_PAINT with an update
        // region), as well as what changed.
        let asked = asked_to_paint(win.hwnd);
        egui_winit::update_viewport_info(&mut self.info, &self.ctx, &win.window, false);
        let mut raw = win.state.take_egui_input(&win.window);
        raw.viewports = std::iter::once((ViewportId::ROOT, self.info.clone())).collect();
        self.info.events.clear();
        app.drops.extend(super::dropfiles::take());
        if let Some(ev) = app.take_injected() {
            raw.events.extend(ev);
            self.ctx.request_repaint();
        }

        let frame_ms = self.frame_ms;
        let out = self.ctx.run_ui(raw, |ui| app.frame(ui, frame_ms));
        win.state.handle_platform_output(&win.window, out.platform_output);

        let mut delta = out.textures_delta;
        self.textures.update(&delta);
        let ppp = out.pixels_per_point;
        let prims = self.ctx.tessellate(out.shapes, ppp);
        let (cw, ch) = (w.get() as usize, h.get() as usize);
        let clear = self.ctx.global_style().visuals.panel_fill;
        let all = Area::all(cw, ch);
        // A new size, scale, background or texture (glyphs added to the
        // font atlas, an icon loaded) can change any pixel.
        let redraw = if std::mem::take(&mut self.redraw_all)
            || (self.canvas.w, self.canvas.h) != (cw, ch)
            || self.drawn_with != (clear, ppp)
            || !delta.set.is_empty()
        {
            Some(all)
        } else {
            raster::changed(&self.drawn, &prims, ppp, cw, ch)
        };
        self.canvas.resize(cw, ch);
        if let Some(area) = redraw {
            raster::render_area(&mut self.canvas, &prims, &self.textures, ppp, clear, self.threads, area);
        }
        self.drawn = prims;
        self.drawn_with = (clear, ppp);
        self.textures.free(&delta);
        // Applied; egui's debug check panics on a delta dropped uncleared.
        delta.clear();

        let canvas = &self.canvas;
        let shown = win.surface.resize(w, h).and_then(|()| {
            let mut buf = win.surface.buffer_mut()?;
            // The buffer holds the last frame shown, unless it is new.
            let (copy, show) = if buf.age() == 0 {
                (Some(all), Some(all))
            } else {
                let show = match (redraw, asked) {
                    (Some(a), Some(b)) => Some(a.union(b.within(cw, ch))),
                    (a, b) => a.or(b.map(|b| b.within(cw, ch))),
                };
                (redraw, show.filter(|a| !a.is_empty()))
            };
            if let Some(a) = copy {
                for y in a.y0..a.y1 {
                    let row = y * cw;
                    buf[row + a.x0..row + a.x1].copy_from_slice(&canvas.px[row + a.x0..row + a.x1]);
                }
            }
            match show.and_then(damage) {
                Some(r) => buf.present_with_damage(&[r]),
                None => Ok(()),
            }
        });
        if let Err(e) = shown {
            self.error = Some(format!("can't draw the window: {e}"));
            self.close(el);
            return;
        }
        self.frame_ms = t0.elapsed().as_secs_f32() * 1000.0;
        // After the frame is shown: a drag out of the window runs the
        // shell's drag loop, which blocks until the drop. Paints Windows
        // asks for meanwhile are never seen here: show it all afterwards.
        if app.drag_out.is_some() || app.shell_menu.is_some() {
            self.redraw_all = true;
        }
        app.run_drag_out(&self.ctx);
        app.run_shell_menu(&self.ctx);

        let mut close = false;
        for (id, vo) in out.viewport_output {
            if id != ViewportId::ROOT {
                continue;
            }
            close = vo.commands.iter().any(|c| matches!(c, ViewportCommand::Close));
            let mut actions = Vec::new();
            egui_winit::process_viewport_commands(
                &self.ctx,
                &mut self.info,
                vo.commands,
                &win.window,
                &mut actions,
            );
            for a in actions {
                match a {
                    egui_winit::ActionRequested::Screenshot(cb) => {
                        cb.complete(Arc::new(self.canvas.to_image()));
                    }
                    egui_winit::ActionRequested::Cut => {
                        win.state.egui_input_mut().events.push(egui::Event::Cut);
                    }
                    egui_winit::ActionRequested::Copy => {
                        win.state.egui_input_mut().events.push(egui::Event::Copy);
                    }
                    egui_winit::ActionRequested::Paste => {
                        if let Some(t) = win.state.clipboard_text() {
                            let t = t.replace("\r\n", "\n");
                            win.state.egui_input_mut().events.push(egui::Event::Paste(t));
                        }
                    }
                    _ => {}
                }
            }
            // "Repaint now" is capped at 60 frames a second, as vsync does
            // for the GPU path: without it, anything that asks for a frame
            // every frame (an animation) keeps a core busy drawing. Input
            // still redraws at once; `bench_frames` wants frames back to back,
            // and so does the window filling in as it opens.
            let delay = if app.benching() || settling {
                vo.repaint_delay
            } else {
                vo.repaint_delay.max(MIN_FRAME.saturating_sub(t0.elapsed()))
            };
            if delay == Duration::ZERO {
                win.window.request_redraw();
            } else if let Some(at) = Instant::now().checked_add(delay) {
                self.next_paint = Some(self.next_paint.map_or(at, |n| n.min(at)));
            }
        }
        if close {
            self.close(el);
        }
    }
}

/// The part of the window Windows has marked for painting, if any: set when
/// it was uncovered, restored or otherwise needs its pixels again, and empty
/// for the paints asked for with `request_redraw`. Read during WM_PAINT,
/// before it is cleared.
fn asked_to_paint(hwnd: isize) -> Option<Area> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::GetUpdateRect;
    if hwnd == 0 {
        return None;
    }
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: the window is alive (it is being painted) and `r` is a valid RECT.
    let any = unsafe { GetUpdateRect(hwnd as _, &mut r, 0) } != 0;
    let n = |v: i32| v.max(0) as usize;
    let a = Area { x0: n(r.left), y0: n(r.top), x1: n(r.right), y1: n(r.bottom) };
    (any && !a.is_empty()).then_some(a)
}

/// `a` as softbuffer's damage rectangle.
fn damage(a: Area) -> Option<softbuffer::Rect> {
    Some(softbuffer::Rect {
        x: u32::try_from(a.x0).ok()?,
        y: u32::try_from(a.y0).ok()?,
        width: NonZeroU32::new(u32::try_from(a.x1.checked_sub(a.x0)?).ok()?)?,
        height: NonZeroU32::new(u32::try_from(a.y1.checked_sub(a.y0)?).ok()?)?,
    })
}

impl Soft {
    /// Redraw for input: at once, unless the last frame was under a 60th of
    /// a second ago, then when that is up. The pointer moves hundreds of
    /// times a second; egui gathers the moves in between into one frame.
    fn redraw_for_input(&mut self) {
        let Some(win) = &self.win else { return };
        match self.last_paint.map(|t| t + MIN_FRAME) {
            Some(at) if at > Instant::now() => {
                self.next_paint = Some(self.next_paint.map_or(at, |n| n.min(at)));
            }
            _ => win.window.request_redraw(),
        }
    }
}

impl ApplicationHandler<Wake> for Soft {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.win.is_none()
            && let Err(e) = self.open(el)
        {
            self.error = Some(e);
            el.exit();
        }
    }

    fn user_event(&mut self, _el: &ActiveEventLoop, Wake(at): Wake) {
        // egui asks for frames this way too (on hover changes, among
        // others): the same 60 a second as in `paint`.
        let benching = self.app.as_ref().is_some_and(App::benching);
        let settling = self.opened.is_some_and(|t| t.elapsed() < SETTLE);
        let at = match self.last_paint {
            Some(t) if !benching && !settling => at.max(t + MIN_FRAME),
            _ => at,
        };
        self.next_paint = Some(self.next_paint.map_or(at, |n| n.min(at)));
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            // Moving doesn't change the contents (see NoRepaintOnMove).
            WindowEvent::Moved(p) => {
                self.track(Some(p));
                return;
            }
            WindowEvent::Resized(_) => {
                self.track(None);
                self.redraw_all = true;
            }
            WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::ThemeChanged(_)
            | WindowEvent::Focused(true)
            | WindowEvent::Occluded(false) => self.redraw_all = true,
            WindowEvent::CloseRequested => {
                self.close(el);
                return;
            }
            WindowEvent::RedrawRequested => {
                self.paint(el);
                return;
            }
            WindowEvent::ModifiersChanged(m) => self.ctrl = m.state().control_key(),
            WindowEvent::KeyboardInput { event: ref k, .. } if self.ctrl && k.state.is_pressed() => {
                use winit::keyboard::{Key, KeyCode, PhysicalKey};
                let v = matches!(&k.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("v"))
                    || k.physical_key == PhysicalKey::Code(KeyCode::KeyV);
                if v && let Some(app) = self.app.as_mut() {
                    app.paste_key = true;
                }
            }
            _ => {}
        }
        let motion = matches!(
            event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::CursorEntered { .. }
                | WindowEvent::CursorLeft { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::Touch(_)
                | WindowEvent::PinchGesture { .. }
                | WindowEvent::PanGesture { .. }
                | WindowEvent::RotationGesture { .. }
        );
        if let Some(win) = self.win.as_mut()
            && win.state.on_window_event(&win.window, &event).repaint
        {
            if motion {
                self.redraw_for_input();
            } else {
                win.window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        match self.next_paint {
            Some(at) if at <= Instant::now() => {
                self.next_paint = None;
                if let Some(win) = &self.win {
                    win.window.request_redraw();
                }
                el.set_control_flow(ControlFlow::Wait);
            }
            Some(at) => el.set_control_flow(ControlFlow::WaitUntil(at)),
            None => el.set_control_flow(ControlFlow::Wait),
        }
    }
}

//! The window: egui drawn on the CPU (`raster.rs`) and shown with
//! softbuffer. This is the only renderer; no GPU is used.
//!
//! It began as the fallback for machines without a GPU, where wgpu fell
//! back to Microsoft's software rasterizer (WARP): measured on the test VM
//! over Remote Desktop that took 50-95 ms per frame with ~10 cores busy.
//! Drawing egui's few thousand triangles ourselves and handing Windows a
//! finished bitmap is far cheaper, and needs no graphics driver at all.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{self, ViewportCommand, ViewportId, ViewportInfo};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use super::raster::{self, Canvas, Textures};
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

/// Sent from any thread when egui wants a repaint at `0`.
struct Wake(Instant);

struct Win {
    window: Arc<Window>,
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
        let mut attrs = Window::default_attributes().with_title("BackThatUp");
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
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = window.window_handle()
                && let RawWindowHandle::Win32(w) = h.as_raw()
            {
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
        let prims = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        self.canvas.resize(w.get() as usize, h.get() as usize);
        let clear = self.ctx.global_style().visuals.panel_fill;
        raster::render(
            &mut self.canvas,
            &prims,
            &self.textures,
            out.pixels_per_point,
            clear,
            self.threads,
        );
        self.textures.free(&delta);
        // Applied; egui's debug check panics on a delta dropped uncleared.
        delta.clear();

        let shown = win.surface.resize(w, h).and_then(|()| {
            let mut buf = win.surface.buffer_mut()?;
            buf.copy_from_slice(&self.canvas.px);
            buf.present()
        });
        if let Err(e) = shown {
            self.error = Some(format!("can't draw the window: {e}"));
            self.close(el);
            return;
        }
        self.frame_ms = t0.elapsed().as_secs_f32() * 1000.0;
        // After the frame is shown: a drag out of the window runs the
        // shell's drag loop, which blocks until the drop.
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
            // still redraws at once; `bench_frames` wants frames back to back.
            let delay = if app.benching() {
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
        self.next_paint = Some(self.next_paint.map_or(at, |n| n.min(at)));
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            // Moving doesn't change the contents (see NoRepaintOnMove).
            WindowEvent::Moved(p) => {
                self.track(Some(p));
                return;
            }
            WindowEvent::Resized(_) => self.track(None),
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
        if let Some(win) = self.win.as_mut()
            && win.state.on_window_event(&win.window, &event).repaint
        {
            win.window.request_redraw();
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

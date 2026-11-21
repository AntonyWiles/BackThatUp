//! Software rendering: egui drawn on the CPU (`raster.rs`) and shown with
//! softbuffer, for machines where wgpu has no GPU to use.
//!
//! Without a GPU, as in a VM or over Remote Desktop, wgpu falls back to
//! Microsoft's software rasterizer (WARP). Measured on the test VM over
//! Remote Desktop it took 50-95 ms per frame with ~10 cores busy, so
//! anything that animates or follows the mouse (dragging a window inside
//! ours) stuttered. Drawing egui's few thousand triangles ourselves and
//! handing Windows a finished bitmap is far cheaper.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::App as _;
use eframe::egui::{self, ViewportCommand, ViewportId, ViewportInfo};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use super::raster::{self, Canvas, Textures};
use super::App;

/// If wgpu would draw on the CPU here, why (the adapter it would use).
pub fn wgpu_is_software() -> Option<String> {
    use eframe::wgpu;
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    match block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) {
        Ok(a) => {
            let info = a.get_info();
            (info.device_type == wgpu::DeviceType::Cpu).then_some(info.name)
        }
        Err(e) => Some(format!("no graphics adapter ({e})")),
    }
}

/// wgpu's native futures are ready at once; no executor needed.
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::yield_now();
    }
}

type MakeApp = Box<dyn FnOnce(&egui::Context) -> App>;

/// Run the window with the software renderer until it is closed.
pub fn run(make_app: MakeApp) -> Result<(), String> {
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
}

impl Soft {
    fn open(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let attrs = Window::default_attributes()
            .with_title("BackThatUp")
            .with_inner_size(LogicalSize::new(super::DEFAULT_SIZE[0], super::DEFAULT_SIZE[1]))
            .with_min_inner_size(LogicalSize::new(super::MIN_SIZE[0], super::MIN_SIZE[1]));
        let window = Arc::new(el.create_window(attrs).map_err(|e| e.to_string())?);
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
        el.exit();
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

        let frame_ms = self.frame_ms;
        let out = self.ctx.run_ui(raw, |ui| app.frame(ui, frame_ms));
        win.state.handle_platform_output(&win.window, out.platform_output);

        self.textures.update(&out.textures_delta);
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
        self.textures.free(&out.textures_delta);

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
            WindowEvent::Moved(_) => return,
            WindowEvent::CloseRequested => {
                self.close(el);
                return;
            }
            WindowEvent::RedrawRequested => {
                self.paint(el);
                return;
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

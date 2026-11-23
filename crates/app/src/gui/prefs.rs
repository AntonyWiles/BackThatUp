//! The Settings tab: administrator rights, the background service, and
//! where BackThatUp keeps its files. Also the banner shown when the window
//! runs without administrator rights.

use std::time::{Duration, Instant};

use egui::{self, Color32, Margin, RichText};

use super::App;
use super::style::{self, AMBER, GREEN, MUTED, icon};
use crate::service::{self, State};
use crate::settings::Settings;

pub struct View {
    pub settings: Option<Settings>,
    /// The service's state, and when it was asked.
    service: Option<(Result<State, String>, Instant)>,
    /// The banner was closed for this session.
    pub banner_closed: bool,
    pub elevated: bool,
}

impl Default for View {
    fn default() -> Self {
        View {
            settings: None,
            service: None,
            banner_closed: false,
            elevated: crate::elevate::is_elevated(),
        }
    }
}

impl View {
    /// The service's state, asked again every few seconds.
    pub fn service_state(&mut self) -> Result<State, String> {
        let stale = self
            .service
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(3));
        if stale {
            self.service = Some((service::status(), Instant::now()));
        }
        self.service.as_ref().map(|(s, _)| s.clone()).unwrap_or(Ok(State::NotInstalled))
    }

    pub fn forget_service_state(&mut self) {
        self.service = None;
    }
}

/// Start this program again as administrator (Windows asks first) and close
/// this window once the new one has started.
pub fn restart_as_admin(app: &mut App, ctx: &egui::Context) {
    let mut args: Vec<String> = std::env::args().skip(1).filter(|a| a != "--no-elevate").collect();
    args.push("--no-elevate".into());
    match crate::elevate::relaunch_elevated(&args) {
        Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        Err(e) => app.toast(e, false),
    }
}

/// Run `btu service <what>` as administrator (Windows asks first), for a
/// window that has no administrator rights itself.
fn service_elevated(app: &mut App, what: &str) -> Result<String, String> {
    let mut args = vec!["service".to_string(), what.to_string()];
    args.push("--config".into());
    args.push(app.store.config_path.to_string_lossy().into_owned());
    crate::elevate::relaunch_elevated(&args)?;
    Ok(format!("Asked Windows to {what} the service as administrator"))
}

/// Install, start, stop or remove the service, as administrator.
pub fn service_action(app: &mut App, what: &str) -> Result<String, String> {
    if !matches!(what, "install" | "uninstall" | "start" | "stop") {
        return Err(format!("unknown service action '{what}'"));
    }
    app.prefs.forget_service_state();
    if !app.prefs.elevated {
        return service_elevated(app, what);
    }
    match what {
        "install" => {
            let m = service::install(&app.store.config_path)?;
            // A window scheduler would hold the lock the service needs.
            app.set_agent(false);
            Ok(match service::start() {
                Ok(s) => format!("{m}; {s}"),
                Err(e) => format!("{m}; {e}"),
            })
        }
        "uninstall" => service::uninstall(),
        "start" => {
            app.set_agent(false);
            service::start()
        }
        "stop" => service::stop(),
        other => Err(format!("unknown service action '{other}'")),
    }
}

/// Turn "always start as administrator" on or off.
pub fn set_always_admin(app: &mut App, on: bool) -> Result<String, String> {
    let mut s = app.prefs.settings.clone().unwrap_or_else(|| Settings::load(&app.store));
    s.always_admin = on;
    s.save(&app.store)?;
    app.prefs.settings = Some(s);
    Ok(if on {
        "BackThatUp will start as administrator from now on".into()
    } else {
        "BackThatUp will start with normal rights".into()
    })
}

/// The banner at the top of the window when it has no administrator rights.
pub fn banner(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    if app.prefs.elevated || app.prefs.banner_closed {
        return;
    }
    let mut restart = false;
    let mut always = false;
    egui::Panel::top("admin_banner")
        .frame(
            egui::Frame::new()
                .fill(Color32::from_rgb(70, 54, 20))
                .inner_margin(Margin::symmetric(12, 8)),
        )
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(icon::SHIELD).color(AMBER).size(18.0));
                ui.label(RichText::new("Not running as administrator.").strong());
                ui.label(
                    RichText::new("Files open in other programs can't be read from a shadow copy.")
                        .color(MUTED),
                );
                if style::primary(ui, true, icon::SHIELD, "Restart as administrator").clicked() {
                    restart = true;
                }
                if ui.button("Always run as administrator").clicked() {
                    always = true;
                }
                if style::icon_button(ui, icon::CLOSE, "Not now").clicked() {
                    app.prefs.banner_closed = true;
                }
            });
        });
    if always {
        match set_always_admin(app, true) {
            Ok(_) => restart = true,
            Err(e) => app.toast(e, false),
        }
    }
    if restart {
        restart_as_admin(app, ctx);
    }
}

/// The Settings tab.
pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    if app.prefs.settings.is_none() {
        app.prefs.settings = Some(Settings::load(&app.store));
    }
    let mut always = app.prefs.settings.as_ref().is_some_and(|s| s.always_admin);
    let svc = app.prefs.service_state();
    let elevated = app.prefs.elevated;
    let mut act: Option<&str> = None;
    let mut restart = false;
    let mut always_changed = false;

    egui::ScrollArea::vertical().id_salt("settings_scroll").show(ui, |ui| {
        ui.add_space(6.0);
        ui.label(RichText::new("Settings").family(style::semibold()).size(22.0));
        ui.add_space(8.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::SHIELD, "Administrator rights");
            ui.horizontal(|ui| {
                if elevated {
                    style::dot(ui, GREEN, 5.0);
                    ui.label("This window is running as administrator.");
                } else {
                    style::dot(ui, AMBER, 5.0);
                    ui.label("This window is running without administrator rights.");
                    if style::primary(ui, true, icon::SHIELD, "Restart as administrator").clicked() {
                        restart = true;
                    }
                }
            });
            ui.label(
                RichText::new(
                    "Administrator rights let backups use shadow copies, so files that are open \
                     in other programs (Outlook, databases, browsers) are backed up too.",
                )
                .size(12.5)
                .color(MUTED),
            );
            ui.add_space(4.0);
            if style::switch_row(ui, &mut always, icon::SHIELD, "Always start BackThatUp as administrator")
                .changed()
            {
                always_changed = true;
            }
            ui.label(
                RichText::new("Windows asks for permission each time the window opens.")
                    .size(12.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::POWER, "Background service");
            ui.label(
                RichText::new(
                    "The service runs scheduled backups with administrator rights, even when \
                     this window is closed or nobody is signed in. While it runs, the window's \
                     own scheduler is not needed.",
                )
                .size(12.5)
                .color(MUTED),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let (color, text) = match &svc {
                    Ok(State::Running) => (GREEN, "Running".to_string()),
                    Ok(State::NotInstalled) => (Color32::GRAY, "Not installed".to_string()),
                    Ok(s) => (AMBER, capital(&s.describe())),
                    Err(e) => (style::RED, e.clone()),
                };
                style::dot(ui, color, 5.0);
                ui.label(RichText::new(text).family(style::semibold()));
                ui.add_space(12.0);
                match svc {
                    Ok(State::NotInstalled) => {
                        if style::primary(ui, true, icon::ADD, "Install and start").clicked() {
                            act = Some("install");
                        }
                    }
                    Ok(State::Running) | Ok(State::StartPending) => {
                        if style::button(ui, icon::CLOSE, "Stop").clicked() {
                            act = Some("stop");
                        }
                        if style::button(ui, icon::DELETE, "Remove").clicked() {
                            act = Some("uninstall");
                        }
                    }
                    Ok(_) => {
                        if style::primary(ui, true, icon::PLAY, "Start").clicked() {
                            act = Some("start");
                        }
                        if style::button(ui, icon::DELETE, "Remove").clicked() {
                            act = Some("uninstall");
                        }
                    }
                    Err(_) => {}
                }
            });
            if !elevated {
                ui.label(
                    RichText::new("Windows will ask for administrator permission.")
                        .size(12.5)
                        .color(MUTED),
                );
            }
        });
        ui.add_space(10.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::FOLDER, "Where BackThatUp keeps its files");
            let dir = app.store.dir();
            for (what, path) in [
                ("Jobs", app.store.config_path.clone()),
                ("Settings", crate::settings::path(&app.store)),
                ("Log", dir.join("logs")),
            ] {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(what).color(MUTED));
                    ui.add_space(6.0);
                    ui.label(RichText::new(path.to_string_lossy()).monospace());
                });
            }
            if style::button(ui, icon::OPEN_FOLDER, "Open the folder").clicked() {
                let _ = std::process::Command::new("explorer").arg(&dir).spawn();
            }
        });
        ui.add_space(10.0);
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::LIBRARY, "About");
            ui.label(format!("BackThatUp {}", env!("CARGO_PKG_VERSION")));
            ui.label(RichText::new(app.perf.renderer.clone()).size(12.5).color(MUTED));
        });
    });

    if always_changed {
        match set_always_admin(app, always) {
            Ok(m) => app.toast(m, true),
            Err(e) => app.toast(e, false),
        }
    }
    if restart {
        restart_as_admin(app, ctx);
    }
    if let Some(a) = act {
        match service_action(app, a) {
            Ok(m) => app.toast(m, true),
            Err(e) => app.toast(e, false),
        }
    }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

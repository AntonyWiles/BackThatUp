//! The Settings tab: view, administrator rights, the background service, the
//! recovery ISO and where BackThatUp keeps its files.

use std::time::{Duration, Instant};

use egui::{self, Color32, RichText};

use super::{App, Done};
use super::style::{self, AMBER, GREEN, MUTED, icon};
use crate::netsession;
use crate::service::{self, State};
use crate::settings::Settings;
use btu_jobs::netshares;

/// A network share the jobs use, and whether the service can sign in to it.
#[derive(Clone)]
struct ShareRow {
    letter: Option<char>,
    unc: String,
    /// The account the service signs in with; None: no sign-in. Always None
    /// without administrator rights (the sign-ins can't be read then).
    user: Option<String>,
}

pub struct View {
    pub settings: Option<Settings>,
    /// The service's state, and when it was asked.
    service: Option<(Result<State, String>, Instant)>,
    /// Network shares for the service, and when they were looked up.
    shares: Option<(Vec<ShareRow>, Instant)>,
    pub elevated: bool,
    /// Where the recovery ISO goes.
    pub iso: String,
    /// The Windows install ISO it is built from (empty: from this PC);
    /// None until the page first looks for one.
    pub windows_iso: Option<String>,
}

impl Default for View {
    fn default() -> Self {
        View {
            settings: None,
            service: None,
            shares: None,
            elevated: crate::elevate::is_elevated(),
            iso: String::new(),
            windows_iso: None,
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
        self.shares = None;
    }

    /// The shares enabled jobs use plus those the service has a sign-in
    /// for, looked up again every few seconds.
    fn shares(&mut self, store: &btu_jobs::Store) -> Vec<ShareRow> {
        let stale = self
            .shares
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(5));
        if stale {
            let jobs = store.load().map(|c| c.jobs).unwrap_or_default();
            let stored = if self.elevated { netshares::load().unwrap_or_default() } else { Vec::new() };
            let mut rows: Vec<ShareRow> = stored
                .iter()
                .map(|s| ShareRow { letter: s.letter, unc: s.unc.clone(), user: Some(s.user.clone()) })
                .collect();
            for (letter, unc) in netsession::unsigned(&jobs, &stored) {
                rows.push(ShareRow { letter, unc, user: None });
            }
            rows.sort_by_key(|a| (a.letter.is_none(), a.letter, a.unc.to_lowercase()));
            self.shares = Some((rows, Instant::now()));
        }
        self.shares.as_ref().map(|(r, _)| r.clone()).unwrap_or_default()
    }
}

/// Sign the service in to network shares, one Windows prompt each, on a
/// background thread. `rows`: (letter, share).
fn sign_in_shares(app: &mut App, ctx: &egui::Context, rows: Vec<(Option<char>, String)>) {
    app.prefs.forget_service_state();
    let owner = super::folder_dialog::owner_hwnd();
    app.spawn(ctx, "Network sign-in", None, move |_, _| {
        let mut done = Vec::new();
        for (letter, unc) in rows {
            match netsession::sign_in(letter, &unc, None, (owner != 0).then_some(owner)) {
                Ok(Some(m)) => done.push(m),
                Ok(None) => {}
                Err(e) => return Done::Message(Err(e)),
            }
        }
        Done::Message(Ok(if done.is_empty() { "No change".into() } else { format!("Service: {}", done.join(", ")) }))
    });
}

/// Sign in to, or forget, a share, as administrator: here when elevated,
/// else through an elevated `btu service sign-in|sign-out`.
fn share_action(app: &mut App, ctx: &egui::Context, row: &ShareRow, sign_in: bool) {
    let place = match row.letter {
        Some(l) => format!("{l}:"),
        None => row.unc.clone(),
    };
    if !app.prefs.elevated {
        let mut args = vec!["service".to_string(), if sign_in { "sign-in" } else { "sign-out" }.to_string(), place];
        if sign_in && row.letter.is_some() {
            args.extend(["--unc".to_string(), row.unc.clone()]);
        }
        args.extend(["--config".to_string(), app.store.config_path.to_string_lossy().into_owned()]);
        app.prefs.forget_service_state();
        if let Err(e) = crate::elevate::relaunch_elevated(&args) {
            app.toast(e, false);
        }
        return;
    }
    if sign_in {
        sign_in_shares(app, ctx, vec![(row.letter, row.unc.clone())]);
        return;
    }
    app.prefs.forget_service_state();
    let p = match row.letter {
        Some(l) => netshares::Place::Letter(l),
        None => netshares::Place::Unc(netshares::unc_root(&row.unc).unwrap_or_default()),
    };
    match netshares::remove(&p) {
        Ok(_) => app.toast(format!("Removed: {place}"), true),
        Err(e) => app.toast(e, false),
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
    // From the file: other tabs save their parts of it too.
    let mut s = Settings::load(&app.store);
    s.always_admin = on;
    s.save(&app.store)?;
    app.prefs.settings = Some(s);
    Ok(if on {
        "BackThatUp will start as administrator from now on".into()
    } else {
        "BackThatUp will start with normal rights".into()
    })
}

/// Whether restores are read back and checked afterwards.
pub fn verify_restore(app: &mut App) -> bool {
    if app.prefs.settings.is_none() {
        app.prefs.settings = Some(Settings::load(&app.store));
    }
    app.prefs.settings.as_ref().is_some_and(|s| s.verify_restore)
}

pub fn set_verify_restore(app: &mut App, on: bool) -> Result<(), String> {
    // From the file: the window place is saved there behind our back.
    let mut s = Settings::load(&app.store);
    s.verify_restore = on;
    app.prefs.settings = Some(s.clone());
    s.save(&app.store)
}

/// Save the "Verify" checkbox if it was changed from `was`.
pub fn keep_verify_restore(app: &mut App, was: bool, now: bool) {
    if was != now
        && let Err(e) = set_verify_restore(app, now)
    {
        app.toast(e, false);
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
    let mut make_iso = false;
    let shares = if matches!(svc, Ok(State::NotInstalled)) { Vec::new() } else { app.prefs.shares(&app.store) };
    let mut share_act: Option<(ShareRow, bool)> = None;
    let mut compact = app.settings.explorer.compact;
    let mut double = app.settings.explorer.tree_double_click;
    let mut light = app.settings.light;
    // Some(false): make the last folder's view the default; Some(true): reset.
    let mut view_act: Option<bool> = None;

    style::page_header(ui, icon::SETTINGS, "Settings", |_| {});
    egui::ScrollArea::vertical().id_salt("settings_scroll").show(ui, |ui| {
        ui.set_max_width(1100.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::LIST, "View");
            ui.horizontal(|ui| {
                ui.label("Theme");
                egui::ComboBox::from_id_salt("view_theme")
                    .width(140.0)
                    .selected_text(if light { "Light" } else { "Dark" })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut light, false, "Dark");
                        ui.selectable_value(&mut light, true, "Light");
                    });
            });
            ui.horizontal(|ui| {
                ui.label("Spacing");
                egui::ComboBox::from_id_salt("view_spacing")
                    .width(140.0)
                    .selected_text(if compact { "Compact" } else { "Comfortable" })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut compact, false, "Comfortable");
                        ui.selectable_value(&mut compact, true, "Compact");
                    });
                ui.label(RichText::new("Compact spaces files and the sidebar like File Explorer").color(MUTED()));
            });
            ui.horizontal(|ui| {
                ui.label("Expand folders");
                egui::ComboBox::from_id_salt("view_expand")
                    .width(140.0)
                    .selected_text(if double { "Double click" } else { "Single click" })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut double, false, "Single click");
                        ui.selectable_value(&mut double, true, "Double click");
                    });
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Each folder keeps its own sort, hidden items and column widths. The sidebar's width,                      its open folders and the split between panes are kept too.",
                )
                .color(MUTED()),
            );
            let last = app.last_folder.clone();
            let own = app.settings.folders.len();
            ui.horizontal(|ui| {
                let r = ui
                    .add_enabled(!last.is_empty(), egui::Button::new("Use the current folder's view as the default"))
                    .on_hover_text("Every folder without a view of its own is shown like this one")
                    .on_disabled_hover_text("Open a folder first");
                if r.clicked() {
                    view_act = Some(false);
                }
                if !last.is_empty() {
                    ui.label(RichText::new(super::explorer::folder_title(&last)).color(MUTED()));
                }
            });
            ui.horizontal(|ui| {
                if ui
                    .button("Reset all views and layout")
                    .on_hover_text("Every folder's view, the default view, the sidebar's width and open folders, and the pane split")
                    .clicked()
                {
                    view_act = Some(true);
                }
                let text = match own {
                    0 => "No folder has a view of its own".to_string(),
                    1 => "1 folder has a view of its own".to_string(),
                    n => format!("{n} folders have a view of their own"),
                };
                ui.label(RichText::new(text).color(MUTED()));
            });
        });
        ui.add_space(10.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::SHIELD, "Administrator rights");
            ui.horizontal(|ui| {
                if elevated {
                    style::dot(ui, GREEN(), 5.0);
                    ui.label("Administrator");
                } else {
                    style::dot(ui, AMBER(), 5.0);
                    ui.label("Not administrator");
                    if style::primary(ui, true, icon::SHIELD, "Restart as administrator").clicked() {
                        restart = true;
                    }
                }
            });
            ui.add_space(4.0);
            if style::switch_row(ui, &mut always, icon::SHIELD, "Always start BackThatUp as administrator")
                .changed()
            {
                always_changed = true;
            }
        });
        ui.add_space(10.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::POWER, "Background service");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let (color, text) = match &svc {
                    Ok(State::Running) => (GREEN(), "Running".to_string()),
                    Ok(State::NotInstalled) => (Color32::GRAY, "Not installed".to_string()),
                    Ok(s) => (AMBER(), capital(&s.describe())),
                    Err(e) => (style::RED(), e.clone()),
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
            if !shares.is_empty() {
                ui.add_space(8.0);
                egui::Grid::new("service_shares").num_columns(4).spacing([16.0, 6.0]).show(ui, |ui| {
                    for row in &shares {
                        ui.label(RichText::new(row.letter.map(|l| format!("{l}:")).unwrap_or_default()).family(style::semibold()));
                        ui.label(&row.unc);
                        ui.horizontal(|ui| match &row.user {
                            Some(u) => {
                                style::dot(ui, GREEN(), 4.0);
                                ui.label(u);
                            }
                            None if elevated => {
                                style::dot(ui, AMBER(), 4.0);
                                ui.label(RichText::new("Not signed in").color(AMBER()));
                            }
                            None => {
                                ui.label(RichText::new("?").color(MUTED()));
                            }
                        });
                        ui.horizontal(|ui| {
                            let label = if row.user.is_some() { "Change" } else { "Sign in" };
                            if style::button(ui, icon::KEY, label).clicked() {
                                share_act = Some((row.clone(), true));
                            }
                            if (row.user.is_some() || !elevated) && style::icon_button(ui, icon::DELETE, "Sign out").clicked() {
                                share_act = Some((row.clone(), false));
                            }
                        });
                        ui.end_row();
                    }
                });
            }
        });
        ui.add_space(10.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::DISC, "Recovery ISO");
            if app.prefs.iso.is_empty() {
                app.prefs.iso = default_iso_path();
            }
            let windows = app.prefs.windows_iso.get_or_insert_with(default_windows_iso);
            ui.horizontal(|ui| {
                ui.label("Windows ISO");
                ui.add(egui::TextEdit::singleline(windows).desired_width(520.0));
                if style::button(ui, icon::OPEN_FOLDER, "Browse").clicked()
                    && let Some(f) = super::folder_dialog::pick_file("Windows ISO", windows, ("Disc images", "*.iso"))
                {
                    *windows = f.to_string_lossy().into_owned();
                }
            });
            ui.label(
                RichText::new(if windows.trim().is_empty() {
                    "None: built from this PC's own boot files and recovery image, which may not start with Secure \
                     Boot on."
                } else {
                    "The boot files and recovery image come from this Windows install ISO, so the disc starts with \
                     Secure Boot on."
                })
                .size(11.5)
                .color(MUTED()),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("File");
                ui.add(egui::TextEdit::singleline(&mut app.prefs.iso).desired_width(520.0));
                let ok = elevated && !app.busy() && app.prefs.iso.trim().to_ascii_lowercase().ends_with(".iso");
                if style::primary(ui, ok, icon::DISC, "Make ISO").clicked() {
                    make_iso = true;
                }
                if !elevated {
                    style::badge(
                        ui,
                        &style::label(icon::WARNING, "Needs administrator rights"),
                        Color32::WHITE,
                        Color32::from_rgb(130, 88, 22),
                    );
                }
            });
        });
        ui.add_space(10.0);

        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::FOLDER, "Where BackThatUp keeps its files");
            let dir = app.store.dir();
            egui::Grid::new("settings_paths").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                for (what, path) in [
                    ("Jobs", app.store.config_path.clone()),
                    ("Settings", crate::settings::path(&app.store)),
                    ("Log", dir.join("logs")),
                ] {
                    ui.label(RichText::new(what).color(MUTED()));
                    ui.label(path.to_string_lossy());
                    ui.end_row();
                }
            });
            ui.add_space(4.0);
            if style::button(ui, icon::OPEN_FOLDER, "Open the folder").clicked() {
                let _ = std::process::Command::new("explorer").arg(&dir).spawn();
            }
        });
        ui.add_space(10.0);
        style::card(ui, |ui| {
            ui.set_width(ui.available_width());
            style::title(ui, icon::LIBRARY, "About");
            ui.label(format!("BackThatUp {}", env!("CARGO_PKG_VERSION")));
        });
    });

    if compact != app.settings.explorer.compact || double != app.settings.explorer.tree_double_click {
        app.settings.explorer.compact = compact;
        app.settings.explorer.tree_double_click = double;
        app.save_settings();
    }
    match view_act {
        Some(true) => {
            super::chrome::reset_layout(app);
            app.toast("Views and layout are back to how they start", true);
        }
        Some(false) => {
            let dir = app.last_folder.clone();
            app.settings.make_default(&dir);
            app.save_settings();
            app.toast("Folders without their own view now show this one", true);
        }
        None => {}
    }
    if light != app.settings.light {
        app.settings.light = light;
        style::set_light(ctx, light);
        app.save_settings();
    }
    if always_changed {
        match set_always_admin(app, always) {
            Ok(m) => app.toast(m, true),
            Err(e) => app.toast(e, false),
        }
    }
    if restart {
        restart_as_admin(app, ctx);
    }
    if make_iso {
        start_iso(app, ctx);
    }
    if let Some((row, sign_in)) = share_act {
        share_action(app, ctx, &row, sign_in);
    }
    if let Some(a) = act {
        match service_action(app, a) {
            Ok(m) => {
                app.toast(m, true);
                // Just installed: sign it in to the shares the jobs use.
                if a == "install" && elevated {
                    let jobs = app.store.load().map(|c| c.jobs).unwrap_or_default();
                    let stored = netshares::load().unwrap_or_default();
                    let missing = netsession::unsigned(&jobs, &stored);
                    if !missing.is_empty() {
                        sign_in_shares(app, ctx, missing);
                    }
                }
            }
            Err(e) => app.toast(e, false),
        }
    }
}

/// The folder a Windows install ISO is looked for in by default.
const WINSRC: &str = ".winsrc";

/// A Windows install ISO in a `.winsrc` folder next to btu.exe or the
/// folder above it (the project's, when btu runs from `dist`); the last by
/// name when there are several (Win11_25H2 after Win11_23H2). Empty: none.
fn default_windows_iso() -> String {
    let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(std::path::Path::to_path_buf)) else {
        return String::new();
    };
    let places = [Some(dir.join(WINSRC)), dir.parent().map(|p| p.join(WINSRC))];
    for place in places.into_iter().flatten() {
        let Ok(rd) = std::fs::read_dir(&place) else { continue };
        let mut isos: Vec<_> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("iso")))
            .collect();
        isos.sort();
        if let Some(p) = isos.pop() {
            return p.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn default_iso_path() -> String {
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Public".into());
    format!(r"{home}\Downloads\BackThatUp Recovery.iso")
}

/// Build the recovery ISO in the background (`btu recovery-iso`).
fn start_iso(app: &mut App, ctx: &egui::Context) {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return app.toast(e.to_string(), false),
    };
    let out = std::path::PathBuf::from(app.prefs.iso.trim());
    let windows = app
        .prefs
        .windows_iso
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(std::path::PathBuf::from);
    // An ISO kept in a `.winsrc` folder has its work files next to it, on
    // the same drive; elsewhere they go in %TEMP%.
    let work = windows
        .as_ref()
        .and_then(|w| w.parent())
        .filter(|d| d.file_name().is_some_and(|n| n.eq_ignore_ascii_case(WINSRC)))
        .map(|d| d.join("work"));
    app.spawn(ctx, "Making the recovery ISO", None, move |set, _| {
        let o = btu_recovery::Options { out: out.clone(), exe, wim: None, windows, work };
        Done::Message(btu_recovery::build(&o, &mut |m| set(m.to_string())).map(|()| {
            let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            format!("Wrote {} ({})", out.display(), btu_scan::human_bytes(size))
        }))
    });
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

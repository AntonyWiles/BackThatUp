//! The Settings tab, one section at a time (picked in a list on its left):
//! view, history, administrator rights and the background service, the
//! recovery ISO, and where BTU keeps its files.

use std::time::{Duration, Instant};

use egui::{self, Color32, RichText};

use super::{App, Done};
use super::style::{self, AMBER, GREEN, MUTED, icon};
use crate::netsession;
use crate::service::{self, State};
use crate::settings::{NewTabPlace, Settings};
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
    /// The section shown.
    pub section: Section,
    /// "Clear all history" was pressed once; asking to be sure.
    clear_confirm: bool,
}

/// A part of the Settings page.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Section {
    #[default]
    View,
    Sidebar,
    Toolbar,
    Tags,
    History,
    Admin,
    Recovery,
    About,
}

const SECTIONS: [(Section, &str, &str); 8] = [
    (Section::View, icon::LIST, "View"),
    (Section::Sidebar, icon::LAYERS, "Sidebar"),
    (Section::Toolbar, icon::SLIDERS, "Toolbar"),
    (Section::Tags, icon::TAG, "Tags"),
    (Section::History, icon::HISTORY, "History"),
    (Section::Admin, icon::SHIELD, "Administrator and service"),
    (Section::Recovery, icon::DISC, "Recovery ISO"),
    (Section::About, icon::LIBRARY, "Files and about"),
];

impl Default for View {
    fn default() -> Self {
        View {
            settings: None,
            service: None,
            shares: None,
            elevated: crate::elevate::is_elevated(),
            iso: String::new(),
            windows_iso: None,
            section: Section::default(),
            clear_confirm: false,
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
        "BTU will start as administrator from now on".into()
    } else {
        "BTU will start with normal rights".into()
    })
}

/// Make Win+E open BTU, or give it back to File Explorer.
pub fn set_win_e(app: &mut App, on: bool) -> Result<String, String> {
    if on { crate::winkey::take()? } else { crate::winkey::give_back()? }
    // From the file: other tabs save their parts of it too.
    let mut s = Settings::load(&app.store);
    s.win_e = on;
    s.save(&app.store)?;
    app.prefs.settings = Some(s);
    Ok(if on {
        "Win+E now opens BTU".into()
    } else {
        "Win+E opens File Explorer again".into()
    })
}

fn tab_place_name(p: NewTabPlace) -> &'static str {
    match p {
        NewTabPlace::NextToCurrent => "Next to the current tab",
        NewTabPlace::End => "At the far right",
    }
}

/// Where tabs opened by Win+E go.
pub fn set_win_e_tab(app: &mut App, p: NewTabPlace) -> Result<(), String> {
    let mut s = Settings::load(&app.store);
    s.win_e_tab = p;
    s.save(&app.store)?;
    app.prefs.settings = Some(s);
    Ok(())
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
    let mut win_e = app.prefs.settings.as_ref().is_some_and(|s| s.win_e);
    let mut win_e_changed = false;
    let was_tab = app.prefs.settings.as_ref().map_or_else(NewTabPlace::default, |s| s.win_e_tab);
    let mut win_e_tab = was_tab;
    let mut make_iso = false;
    let shares = if matches!(svc, Ok(State::NotInstalled)) { Vec::new() } else { app.prefs.shares(&app.store) };
    let mut share_act: Option<(ShareRow, bool)> = None;
    let mut compact = app.settings.explorer.compact;
    let mut double = app.settings.explorer.tree_double_click;
    let mut rename_click = app.settings.explorer.rename_click;
    let mut rename_delay = app.settings.explorer.rename_delay;
    let mut drive_strip = app.settings.explorer.drive_strip;
    let mut live = [app.settings.explorer.live_list, app.settings.explorer.live_file_sizes, app.settings.explorer.live_folder_sizes];
    let mut light = app.settings.light;
    let mut tab_drive = app.settings.tab_drive;
    let mut colors = app.settings.drive_colors.clone();
    // Some(false): make the last folder's view the default; Some(true): reset.
    let mut view_act: Option<bool> = None;

    let mut hist_act: Option<HistAct> = None;
    let mut hist = app.settings.history;

    style::page_header(ui, icon::SETTINGS, "Settings", |_| {});
    let sec = section_list(ui, &mut app.prefs.section);
    if sec != Section::History {
        app.prefs.clear_confirm = false;
    }
    egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| {
        egui::ScrollArea::vertical().id_salt("settings_scroll").show(ui, |ui| {
            ui.set_max_width(1100.0);

            if sec == Section::Sidebar {
                sidebar_section(ui, app);
            }
            if sec == Section::Toolbar {
                toolbar_section(ui, app);
            }
            if sec == Section::Tags {
                super::tags::settings(ui, app);
            }
            if sec == Section::View {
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
                    style::switch_row(ui, &mut tab_drive, icon::DRIVE, "Show the drive in tab names");
                    style::switch_row(ui, &mut drive_strip, icon::DRIVE, "Show drive buttons above each folder pane");
                    style::switch_row(ui, &mut rename_click, icon::RENAME, "Click a selected item again to rename it");
                    ui.add_enabled_ui(rename_click, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Rename delay");
                            ui.add(egui::Slider::new(&mut rename_delay, 200..=2000).step_by(50.0).suffix(" ms"));
                            ui.label(RichText::new("How long after the second click the name opens for editing").color(MUTED()));
                        });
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
                    style::title(ui, icon::REFRESH, "Keeping up to date");
                    ui.label(
                        RichText::new(
                            "BTU hears from Windows when something changes in a folder it shows, so keeping up costs nothing while nothing changes. F5 or the Refresh button reads the folders again whatever is chosen here.",
                        )
                        .color(MUTED()),
                    );
                    ui.add_space(4.0);
                    let rows = [
                        ("Folder lists", "Items added, deleted or renamed by other programs show in the open folders and the sidebar"),
                        ("File sizes", "Files being written (a download, a copy) show their size and date as they grow"),
                        ("Folder sizes", "Scanned folder sizes are corrected as files change inside them: just the folder that changed is counted again. Only on the disks inside this PC, not on network shares or drives attached over USB"),
                    ];
                    use crate::settings::Live;
                    egui::Grid::new("live_grid").num_columns(3).spacing([12.0, 8.0]).show(ui, |ui| {
                        for (i, (name, what)) in rows.into_iter().enumerate() {
                            ui.label(name);
                            style::segmented(
                                ui,
                                &mut live[i],
                                &[(Live::Off, icon::BLOCK, "Only on F5"), (Live::Front, icon::FOLDER, "While BTU is in front"), (Live::Always, icon::REFRESH, "Also in the background")],
                            );
                            ui.label(RichText::new(what).color(MUTED()));
                            ui.end_row();
                        }
                    });
                    ui.label(
                        RichText::new("While BTU is in front: what changed while it was behind other windows shows as soon as it comes back.").color(MUTED()),
                    );
                    ui.add_space(4.0);
                    let ev = if super::sizes::everything_indexed() {
                        "Everything keeps folder sizes: the Size column shows its sizes on the drives it indexes (no scan needed, current within a couple of seconds), and BTU's own scans elsewhere."
                    } else if super::explorer::everything_on() {
                        "Everything is running but doesn't keep folder sizes. Turn on Index folder size in its Options, Indexes and the Size column shows every folder's size from it, with no scan."
                    } else {
                        "With Everything running and keeping folder sizes (its Options, Indexes, Index folder size), the Size column shows them from it, with no scan."
                    };
                    ui.label(RichText::new(ev).color(MUTED()));
                });
                ui.add_space(10.0);
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    style::title(ui, icon::DRIVE, "Drive colours");
                    ui.label(RichText::new("Pinned folders show their drive letter on their icon, in the drive's colour.").color(MUTED()));
                    ui.add_space(4.0);
                    // Every drive there now, and any a pin is on.
                    let mut letters: Vec<char> = app
                        .drives
                        .iter()
                        .filter_map(|d| d.root.chars().next())
                        .chain(app.settings.pins.iter().filter_map(|p| p.chars().next()))
                        .filter(char::is_ascii_alphabetic)
                        .map(|c| c.to_ascii_uppercase())
                        .collect();
                    letters.sort_unstable();
                    letters.dedup();
                    for l in letters {
                        ui.horizontal(|ui| {
                            let key = l.to_string();
                            let mut rgb = colors.get(&key).copied().unwrap_or_else(|| crate::settings::default_drive_color(l));
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(28.0, 22.0), egui::Sense::hover());
                            let c = egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                            super::chrome::drive_badge(ui.painter(), egui::Rect::from_center_size(rect.center() - egui::vec2(4.0, 2.0), egui::vec2(18.0, 18.0)), l, c, style::SURFACE());
                            let name = app
                                .drives
                                .iter()
                                .find(|d| d.root.starts_with(l) || d.root.starts_with(l.to_ascii_lowercase()))
                                .map(|d| super::explorer::folder_title(&d.root))
                                .unwrap_or_else(|| format!("{l}:"));
                            ui.add_sized(egui::vec2(220.0, 22.0), egui::Label::new(name).truncate());
                            if ui.color_edit_button_srgb(&mut rgb).changed() {
                                colors.insert(key.clone(), rgb);
                            }
                            if colors.contains_key(&key) && ui.button("Default").clicked() {
                                colors.remove(&key);
                            }
                        });
                    }
                });
                ui.add_space(10.0);
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    style::title(ui, icon::FOLDER, "Win+E");
                    if style::switch_row(ui, &mut win_e, icon::FOLDER, "Open BTU with Win+E instead of File Explorer")
                        .changed()
                    {
                        win_e_changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("New tabs open");
                        egui::ComboBox::from_id_salt("win_e_tab")
                            .width(200.0)
                            .selected_text(tab_place_name(win_e_tab))
                            .show_ui(ui, |ui| {
                                for p in [NewTabPlace::NextToCurrent, NewTabPlace::End] {
                                    ui.selectable_value(&mut win_e_tab, p, tab_place_name(p));
                                }
                            });
                    });
                    ui.label(
                        RichText::new(
                            "Win+E opens Home in a new tab, in the window already open if there is one. File Explorer's own taskbar icon still opens File Explorer. Turn this off to give Win+E back.",
                        )
                        .color(MUTED()),
                    );
                });
            }

            if sec == Section::History {
                history_section(ui, app, &mut hist, &mut hist_act);
            }

            if sec == Section::Admin {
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
                    if style::switch_row(ui, &mut always, icon::SHIELD, "Always start BTU as administrator")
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
            }

            if sec == Section::Recovery {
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
            }

            if sec == Section::About {
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    style::title(ui, icon::FOLDER, "Where BTU keeps its files");
                    let dir = app.store.dir();
                    egui::Grid::new("settings_paths").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                        for (what, path) in [
                            ("Jobs", app.store.config_path.clone()),
                            ("Settings", crate::settings::path(&app.store)),
                            ("History", crate::history::path(&app.store)),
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
                    ui.label(format!("BTU {}", env!("CARGO_PKG_VERSION")));
                });
            }
        });
    });

    if hist != app.settings.history {
        let fewer_days = hist.days() < app.settings.history.days();
        app.settings.history = hist;
        app.save_settings();
        if fewer_days {
            match app.history.prune(hist.days(), super::now_secs()) {
                Ok(0) => {}
                Ok(n) => app.toast(format!("{n} older history entries removed"), true),
                Err(e) => app.toast(e, false),
            }
        }
    }
    if let Some(a) = hist_act {
        app.prefs.clear_confirm = false;
        let now = super::now_secs();
        let r = match a {
            HistAct::AskClear => {
                app.prefs.clear_confirm = true;
                Ok(None)
            }
            HistAct::Cancel => Ok(None),
            HistAct::Since(secs) => app.history.remove_since(now.saturating_sub(secs)).map(|n| Some(format!("{n} history entries removed"))),
            HistAct::Today => {
                let start = start_of_today(now);
                app.history.remove_since(start).map(|n| Some(format!("{n} history entries from today removed")))
            }
            HistAct::All => app.history.clear().map(|_| Some("History cleared".to_string())),
        };
        match r {
            Ok(Some(m)) => app.toast(m, true),
            Ok(None) => {}
            Err(e) => app.toast(e, false),
        }
    }

    if tab_drive != app.settings.tab_drive || colors != app.settings.drive_colors {
        app.settings.tab_drive = tab_drive;
        app.settings.drive_colors = colors;
        app.save_settings();
    }
    let ex = app.settings.explorer;
    if compact != ex.compact
        || double != ex.tree_double_click
        || rename_click != ex.rename_click
        || rename_delay != ex.rename_delay
        || drive_strip != ex.drive_strip
        || live != [ex.live_list, ex.live_file_sizes, ex.live_folder_sizes]
    {
        app.settings.explorer.live_list = live[0];
        app.settings.explorer.live_file_sizes = live[1];
        app.settings.explorer.live_folder_sizes = live[2];
        app.settings.explorer.compact = compact;
        app.settings.explorer.tree_double_click = double;
        app.settings.explorer.rename_click = rename_click;
        app.settings.explorer.rename_delay = rename_delay;
        app.settings.explorer.drive_strip = drive_strip;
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
    if win_e_tab != was_tab
        && let Err(e) = set_win_e_tab(app, win_e_tab)
    {
        app.toast(e, false);
    }
    if win_e_changed {
        match set_win_e(app, win_e) {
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

/// The Sidebar section: which sections the sidebar shows, in what order.
fn sidebar_section(ui: &mut egui::Ui, app: &mut App) {
    use crate::settings::SideSection;
    let mut items = app.settings.sidebar_items();
    let mut changed = false;
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::LAYERS, "Sidebar sections");
        ui.label(
            RichText::new("Tick the sections to show and drag the handles to put them in order. Click a section's heading in the sidebar to fold it away. Settings stays at the bottom.")
                .color(MUTED()),
        );
        ui.add_space(6.0);
        let n = items.len();
        let moved = style::reorder_rows(ui, "settings_sidebar", n, |ui, k| {
            let it = &mut items[k];
            let glyph = match it.section {
                SideSection::Home => icon::HOME,
                SideSection::Pinned => icon::PIN,
                SideSection::Drives => icon::DRIVE,
                SideSection::Tags => icon::TAG,
                SideSection::Backup => icon::SHIELD,
                SideSection::Tools => icon::BROOM,
            };
            if ui.checkbox(&mut it.shown, "").changed() {
                changed = true;
            }
            ui.label(RichText::new(glyph).color(if it.shown { style::ACCENT() } else { MUTED() }));
            ui.label(RichText::new(it.section.title()).color(if it.shown { style::TEXT() } else { MUTED() }));
            let folded = app.collapsed.contains(it.section.key());
            if it.section != SideSection::Home && folded {
                ui.label(RichText::new("folded").size(11.5).color(MUTED()));
            }
        });
        if let Some((from, to)) = moved {
            let it = items.remove(from);
            items.insert(to, it);
            changed = true;
        }
        ui.add_space(6.0);
        if ui.button("Back to how it starts").on_hover_text("Every section shown, in the starting order").clicked() {
            items = crate::settings::Settings::default().sidebar_items();
            changed = true;
        }
    });
    if changed {
        app.settings.sidebar = items;
        app.save_settings();
    }
}

/// The Toolbar section: which buttons sit right of the snapshot button,
/// in what order.
fn toolbar_section(ui: &mut egui::Ui, app: &mut App) {
    let mut items = app.settings.toolbar_items();
    let mut changed = false;
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::SLIDERS, "Toolbar buttons");
        ui.label(
            RichText::new("Tick the buttons to show right of the snapshot button and drag the handles to put them in order. Collapse all closes every folder in the sidebar and folds away Tools.")
                .color(MUTED()),
        );
        ui.add_space(6.0);
        let n = items.len();
        let moved = style::reorder_rows(ui, "settings_toolbar", n, |ui, k| {
            let it = &mut items[k];
            if ui.checkbox(&mut it.shown, "").changed() {
                changed = true;
            }
            ui.label(RichText::new(super::chrome::tool_glyph(it.button)).color(if it.shown { style::ACCENT() } else { MUTED() }));
            ui.label(RichText::new(it.button.title()).color(if it.shown { style::TEXT() } else { MUTED() }));
        });
        if let Some((from, to)) = moved {
            let it = items.remove(from);
            items.insert(to, it);
            changed = true;
        }
        ui.add_space(6.0);
        if ui.button("Reset toolbar").on_hover_text("Every button shown, in the starting order").clicked() {
            items = crate::settings::Settings::default().toolbar_items();
            changed = true;
        }
    });
    if changed {
        app.settings.toolbar = items;
        app.save_settings();
    }
}

/// The list of sections on the page's left; returns the one shown.
fn section_list(ui: &mut egui::Ui, sec: &mut Section) -> Section {
    egui::Panel::left("settings_sections")
        .resizable(false)
        .exact_size(220.0)
        .show_separator_line(false)
        .frame(egui::Frame::new().inner_margin(egui::Margin { left: 0, right: 14, top: 0, bottom: 0 }))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (s, ic, text) in SECTIONS {
                let on = *sec == s;
                let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 32.0), egui::Sense::click());
                let p = ui.painter();
                if on {
                    p.rect_filled(rect, 6, style::ACCENT_BG());
                    p.rect_filled(egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 8.0), egui::vec2(3.0, 16.0)), 2, style::ACCENT());
                } else if r.hovered() {
                    p.rect_filled(rect, 6, style::HOVER());
                }
                p.text(rect.left_center() + egui::vec2(20.0, 0.0), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(14.0), if on { style::ACCENT() } else { MUTED() });
                p.text(
                    rect.left_center() + egui::vec2(38.0, 0.0),
                    egui::Align2::LEFT_CENTER,
                    text,
                    egui::FontId::new(13.0, if on { style::semibold() } else { egui::FontFamily::Proportional }),
                    style::TEXT(),
                );
                if r.clicked() {
                    *sec = s;
                }
            }
        });
    *sec
}

/// What the History section's buttons asked for.
#[derive(Clone, Copy)]
enum HistAct {
    /// Forget the last this many seconds.
    Since(u64),
    Today,
    AskClear,
    Cancel,
    All,
}

/// Local midnight at the start of the day `now` is in.
fn start_of_today(now: u64) -> u64 {
    match btu_core::time::Local::of(now) {
        Some(l) => now.saturating_sub(l.hour as u64 * 3600 + l.minute as u64 * 60 + l.second as u64),
        None => now - now % 86_400,
    }
}

const KEEP: [(u32, &str); 6] =
    [(1, "1 day"), (7, "1 week"), (14, "2 weeks"), (30, "1 month"), (60, "2 months"), (crate::history::MAX_DAYS, "3 months")];

fn history_section(ui: &mut egui::Ui, app: &App, hist: &mut crate::history::Prefs, act: &mut Option<HistAct>) {
    let entries = app.history.entries();
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::HISTORY, "History");
        ui.label(
            RichText::new(
                "The Home page lists the folders and files opened here and the files copied, moved, renamed or                  deleted, with their full paths and when. It stays on this PC.",
            )
            .color(MUTED()),
        );
        ui.add_space(6.0);
        style::switch_row(ui, &mut hist.on, icon::HISTORY, "Keep a history");
        ui.add_enabled_ui(hist.on, |ui| {
            ui.indent("history_kinds", |ui| {
                style::switch_row(ui, &mut hist.folders, icon::FOLDER, "Folders opened");
                style::switch_row(ui, &mut hist.files, icon::FILE, "Files opened");
                style::switch_row(ui, &mut hist.changes, icon::RENAME, "Copies, moves, renames, deletes and new folders");
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Keep entries for");
                let days = hist.days();
                let shown = KEEP.iter().find(|k| k.0 == days).map_or_else(|| format!("{days} days"), |k| k.1.to_string());
                egui::ComboBox::from_id_salt("history_days").width(140.0).selected_text(shown).show_ui(ui, |ui| {
                    for (d, text) in KEEP {
                        ui.selectable_value(&mut hist.days, d, text);
                    }
                });
                ui.label(RichText::new("At most 3 months; older entries are removed.").color(MUTED()));
            });
        });
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::DELETE, "Clear history");
        let now = super::now_secs();
        egui::Grid::new("history_stats").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            ui.label(RichText::new("Entries").color(MUTED()));
            ui.label(entries.len().to_string());
            ui.end_row();
            if let Some(first) = entries.iter().map(|e| e.t).min() {
                ui.label(RichText::new("Oldest").color(MUTED()));
                ui.label(format!("{} ({})", btu_core::time::date(first), btu_core::time::ago(first, now)));
                ui.end_row();
            }
            ui.label(RichText::new("On disk").color(MUTED()));
            ui.label(btu_scan::human_bytes(app.history.file_size()));
            ui.end_row();
        });
        ui.add_space(6.0);
        let any = !entries.is_empty();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(any, |ui| {
                if style::button(ui, icon::HISTORY, "Clear the last hour").clicked() {
                    *act = Some(HistAct::Since(3600));
                }
                if style::button(ui, icon::HISTORY, "Clear today").clicked() {
                    *act = Some(HistAct::Today);
                }
                if app.prefs.clear_confirm {
                    ui.label(RichText::new("Clear every entry?").color(style::RED()));
                    if style::danger(ui, true, icon::DELETE, "Yes, clear all").clicked() {
                        *act = Some(HistAct::All);
                    }
                    if style::button(ui, icon::CLOSE, "Cancel").clicked() {
                        *act = Some(HistAct::Cancel);
                    }
                } else if style::danger(ui, false, icon::DELETE, "Clear all history").clicked() {
                    *act = Some(HistAct::AskClear);
                }
            });
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new("Single entries: right-click them on the Home page and pick Remove from history.").size(11.5).color(MUTED()),
        );
    });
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
    format!(r"{home}\Downloads\BTU Recovery.iso")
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

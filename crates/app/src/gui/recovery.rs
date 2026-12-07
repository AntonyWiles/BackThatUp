//! The recovery window: what the recovery ISO starts in WinPE (`btu
//! recovery`). Restore plus a Drives page (drives, network shares, storage
//! drivers) and Command prompt / Restart / Shut down.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use btu_scan::{drives, human_bytes};
use egui::{self, Margin, RichText};

use super::style::{self, AMBER, MUTED, icon};
use super::{App, Done, PickTarget, Tab, nav_item, picker};

/// Helpers (net, drvload, wpeutil) run without a console window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Default)]
pub struct View {
    share: String,
    user: String,
    pass: String,
    driver: String,
}

/// Run a program, returning its output or its error text.
fn run(exe: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("{exe}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .chain(text.lines())
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("failed")
            .to_string();
        Err(line)
    }
}

/// `wpeutil reboot` / `wpeutil shutdown`; outside WinPE, `shutdown`.
fn power(restart: bool) {
    let pe = run(
        "wpeutil.exe",
        &[if restart { "reboot" } else { "shutdown" }],
    );
    if pe.is_err() {
        let _ = Command::new("shutdown.exe")
            .args([if restart { "/r" } else { "/s" }, "/t", "0"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

/// Use the screen's largest mode: WinPE starts at whatever the firmware set.
pub fn largest_screen_mode() {
    use windows_sys::Win32::Graphics::Gdi::{
        CDS_FULLSCREEN, ChangeDisplaySettingsW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL,
        DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
    };
    // SAFETY: DEVMODEW is plain data; dmSize is set before each call.
    unsafe {
        let mut cur: DEVMODEW = std::mem::zeroed();
        cur.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut cur) == 0 {
            return;
        }
        let mut modes: Vec<DEVMODEW> = Vec::new();
        let mut i = 0;
        loop {
            let mut m: DEVMODEW = std::mem::zeroed();
            m.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(std::ptr::null(), i, &mut m) == 0 {
                break;
            }
            i += 1;
            // Up to 1920 wide: the window is laid out for 1080p, and
            // bigger modes on the basic display driver only make it slow.
            if m.dmBitsPerPel >= 24 && m.dmPelsWidth <= 1920 {
                modes.push(m);
            }
        }
        let area = |d: &DEVMODEW| d.dmPelsWidth as u64 * d.dmPelsHeight as u64;
        modes.sort_by_key(|m| std::cmp::Reverse((area(m), m.dmBitsPerPel)));
        modes.dedup_by_key(|m| (m.dmPelsWidth, m.dmPelsHeight));
        // The basic display driver lists modes it then refuses (on BIOS
        // machines, the VBE ones it can't switch to): try each, largest first.
        for mut m in modes.into_iter().filter(|m| area(m) > area(&cur)) {
            m.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
            let r = ChangeDisplaySettingsW(&m, CDS_FULLSCREEN);
            if r == DISP_CHANGE_SUCCESSFUL {
                crate::applog::log(&format!("recovery: screen {}x{}", m.dmPelsWidth, m.dmPelsHeight));
                return;
            }
            crate::applog::log(&format!(
                "recovery: screen {}x{} refused ({r})",
                m.dmPelsWidth, m.dmPelsHeight
            ));
        }
    }
}

/// The menu: Restore, Drives, and the power buttons at the bottom.
pub fn nav(app: &mut App, ui: &mut egui::Ui) {
    egui::Panel::left("nav")
        .exact_size(176.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(style::NAV())
                .inner_margin(Margin::symmetric(10, 12)),
        )
        .show(ui, |ui| {
            ui.label(
                RichText::new(style::label(icon::SHIELD, "Recovery"))
                    .family(style::semibold())
                    .size(15.0),
            );
            ui.add_space(10.0);
            for (t, ic, label) in [
                (Tab::Restore, icon::HISTORY, "Restore"),
                (Tab::Disks, icon::LAYERS, "Disks"),
                (Tab::Drives, icon::DRIVE, "Drives"),
            ] {
                if nav_item(ui, app.tab == t, ic, label).clicked() {
                    app.tab = t;
                    if t == Tab::Drives {
                        app.drives = drives::list();
                    }
                    if t == Tab::Disks {
                        super::disks::load(app, ui.ctx());
                    }
                }
            }
            ui.add_space((ui.available_height() - 110.0).max(8.0));
            if nav_item(ui, false, icon::TERMINAL, "Command prompt").clicked() {
                // Through `start`, so it gets a console of its own: this
                // process has none to hand down.
                // A title of its own: with an empty one, cmd says "Not
                // enough memory resources" after every command.
                let _ = Command::new("cmd.exe")
                    .args(["/c", "start", "Command prompt", "cmd.exe"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
            if nav_item(ui, false, icon::REPEAT, "Restart").clicked() {
                app.rec_confirm = Some(true);
            }
            if nav_item(ui, false, icon::POWER, "Shut down").clicked() {
                app.rec_confirm = Some(false);
            }
        });
    if let Some(restart) = app.rec_confirm {
        let busy = app.busy();
        egui::Window::new(if restart { "Restart" } else { "Shut down" })
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ui.ctx(), |ui| {
                if busy {
                    ui.colored_label(AMBER(), style::label(icon::WARNING, "A restore is running"));
                    ui.add_space(6.0);
                }
                ui.horizontal(|ui| {
                    let text = if restart { "Restart" } else { "Shut down" };
                    if style::danger(
                        ui,
                        true,
                        if restart { icon::REPEAT } else { icon::POWER },
                        text,
                    )
                    .clicked()
                    {
                        power(restart);
                    }
                    if ui.button("Cancel").clicked() {
                        app.rec_confirm = None;
                    }
                });
            });
    }
}

/// The Drives page: every drive, network shares and storage drivers.
pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let busy = app.busy();
    let mut refresh = false;
    style::page_header(ui, icon::DRIVE, "Drives", |ui| {
        if style::icon_button(ui, icon::REFRESH, "Refresh").clicked() {
            refresh = true;
        }
    });
    if refresh {
        app.drives = drives::list();
    }
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            style::card(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Grid::new("rec_drives")
                    .num_columns(5)
                    .spacing([28.0, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for h in ["Drive", "Label", "File system", "Size", "Free"] {
                            ui.label(RichText::new(h).color(MUTED()));
                        }
                        ui.end_row();
                        for d in &app.drives {
                            ui.label(RichText::new(&d.root).family(style::semibold()));
                            ui.label(&d.label);
                            ui.label(&d.filesystem);
                            ui.label(d.total.map(human_bytes).unwrap_or_default());
                            ui.label(d.free.map(human_bytes).unwrap_or_default());
                            ui.end_row();
                        }
                    });
            });
            ui.add_space(10.0);
            ui.columns(2, |cols| {
                style::card(&mut cols[0], |ui| {
                    ui.set_width(ui.available_width());
                    style::title(ui, icon::FOLDER, "Network share");
                    egui::Grid::new("rec_share")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Share");
                            ui.add(
                                egui::TextEdit::singleline(&mut app.rec.share)
                                    .desired_width(360.0),
                            );
                            ui.end_row();
                            ui.label("User");
                            ui.add(
                                egui::TextEdit::singleline(&mut app.rec.user)
                                    .desired_width(360.0),
                            );
                            ui.end_row();
                            ui.label("Password");
                            ui.add(
                                egui::TextEdit::singleline(&mut app.rec.pass)
                                    .password(true)
                                    .desired_width(360.0),
                            );
                            ui.end_row();
                        });
                    ui.add_space(6.0);
                    let ok = !busy && app.rec.share.trim().starts_with(r"\\");
                    if style::primary(ui, ok, icon::DRIVE, "Connect").clicked() {
                        let (share, user, pass) = (
                            app.rec.share.trim().to_string(),
                            app.rec.user.trim().to_string(),
                            app.rec.pass.clone(),
                        );
                        app.spawn(ctx, format!("Connecting {share}"), None, move |_, _| {
                            let mut args = vec!["use".to_string(), "*".into(), share.clone()];
                            if !user.is_empty() {
                                args.push(pass);
                                args.push(format!("/user:{user}"));
                            }
                            args.push("/persistent:no".into());
                            let a: Vec<&str> = args.iter().map(String::as_str).collect();
                            Done::Message(run("net.exe", &a).map(|out| {
                                let letter = out
                                    .split_whitespace()
                                    .find(|w| w.len() == 2 && w.ends_with(':'));
                                match letter {
                                    Some(l) => format!("{share} is {l}"),
                                    None => format!("Connected {share}"),
                                }
                            }))
                        });
                        app.rec.pass.clear();
                    }
                });
                style::card(&mut cols[1], |ui| {
                    ui.set_width(ui.available_width());
                    style::title(ui, icon::SETTINGS, "Driver");
                    ui.horizontal(|ui| {
                        ui.label(".inf");
                        ui.add(
                            egui::TextEdit::singleline(&mut app.rec.driver)
                                .desired_width((ui.available_width() - 90.0).max(120.0)),
                        );
                        let start = app.rec.driver.clone();
                        picker::button(&mut app.picker, ui, PickTarget::Driver, &start);
                    });
                    if let Some(f) = picker::inline(&mut app.picker, ui, PickTarget::Driver) {
                        app.rec.driver = f;
                    }
                    ui.add_space(6.0);
                    let ok = !busy && app.rec.driver.trim().to_ascii_lowercase().ends_with(".inf");
                    if style::primary(ui, ok, icon::ADD, "Load").clicked() {
                        let inf = app.rec.driver.trim().to_string();
                        app.spawn(ctx, format!("Loading {inf}"), None, move |_, _| {
                            Done::Message(
                                run("drvload.exe", &[&inf]).map(|_| format!("Loaded {inf}")),
                            )
                        });
                    }
                });
            });
        });
}

//! Drive and folder picker: drives at the top, then folders, one level at a
//! time. Built in rather than the Windows dialog so it can show free space
//! and works the same everywhere in the app.

use std::path::{Path, PathBuf};

use btu_scan::{drives, human_bytes};
use eframe::egui;

use super::App;

/// Which field the chosen folder goes into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum Target {
    EditorAddSource,
    EditorDest,
    RestoreRepo,
    RestoreTarget,
    MapRoot,
    LogRepo,
}

pub struct Picker {
    target: Target,
    /// `None`: the list of drives.
    dir: Option<PathBuf>,
    folders: Vec<String>,
    typed: String,
    new_folder: String,
    error: Option<String>,
    drives: Vec<drives::Drive>,
}

impl Picker {
    pub fn new(target: Target, start: &str) -> Picker {
        let mut p = Picker {
            target,
            dir: None,
            folders: Vec::new(),
            typed: String::new(),
            new_folder: String::new(),
            error: None,
            drives: drives::list(),
        };
        // Start at the given folder, or the nearest one that exists.
        let mut start = PathBuf::from(start.trim());
        while !start.as_os_str().is_empty() && !start.is_dir() {
            if !start.pop() {
                break;
            }
        }
        if start.is_dir() {
            p.go(Some(start));
        }
        p
    }

    fn go(&mut self, dir: Option<PathBuf>) {
        self.error = None;
        self.folders.clear();
        if let Some(d) = &dir {
            match std::fs::read_dir(d) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        if e.file_type().is_ok_and(|t| t.is_dir()) {
                            self.folders
                                .push(e.file_name().to_string_lossy().into_owned());
                        }
                    }
                    self.folders.sort_by_key(|f| f.to_lowercase());
                }
                Err(e) => self.error = Some(e.to_string()),
            }
            self.typed = d.to_string_lossy().into_owned();
        } else {
            self.typed.clear();
        }
        self.dir = dir;
    }
}

pub fn window(app: &mut App, ctx: &egui::Context) {
    let Some(p) = app.picker.as_mut() else { return };
    let mut chosen: Option<PathBuf> = None;
    let mut close = false;
    let mut nav: Option<Option<PathBuf>> = None;

    egui::Window::new("Choose a folder")
        .collapsible(false)
        .default_size([520.0, 480.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Drives").clicked() {
                    nav = Some(None);
                }
                if let Some(d) = &p.dir
                    && ui.button("Up").clicked()
                {
                    nav = Some(d.parent().map(Path::to_path_buf));
                }
                let r = ui.add(egui::TextEdit::singleline(&mut p.typed).desired_width(300.0));
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let t = PathBuf::from(p.typed.trim());
                    if t.is_dir() {
                        nav = Some(Some(t));
                    } else {
                        p.error = Some("That folder doesn't exist".into());
                    }
                }
            });
            if let Some(e) = &p.error {
                ui.colored_label(egui::Color32::from_rgb(220, 70, 60), e);
            }
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    match &p.dir {
                        None => {
                            for d in &p.drives {
                                let free = match (d.free, d.total) {
                                    (Some(f), Some(t)) => {
                                        format!("{} free of {}", human_bytes(f), human_bytes(t))
                                    }
                                    _ => "not ready".into(),
                                };
                                let text = format!(
                                    "{}   {}  {}  {}",
                                    d.root,
                                    if d.label.is_empty() {
                                        d.kind.as_str()
                                    } else {
                                        &d.label
                                    },
                                    d.filesystem,
                                    free
                                );
                                if ui.selectable_label(false, text).clicked() {
                                    nav = Some(Some(PathBuf::from(&d.root)));
                                }
                            }
                            ui.weak("Click a drive to open it.");
                        }
                        Some(dir) => {
                            if p.folders.is_empty() {
                                ui.weak("(no folders here)");
                            }
                            for f in &p.folders {
                                if ui.selectable_label(false, format!("{f}/")).clicked() {
                                    nav = Some(Some(dir.join(f)));
                                }
                            }
                        }
                    }
                });
            ui.separator();
            if let Some(dir) = p.dir.clone() {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut p.new_folder)
                            .hint_text("new folder name")
                            .desired_width(180.0),
                    );
                    if ui
                        .add_enabled(
                            !p.new_folder.trim().is_empty(),
                            egui::Button::new("Create folder"),
                        )
                        .clicked()
                    {
                        let nd = dir.join(p.new_folder.trim());
                        match std::fs::create_dir(&nd) {
                            Ok(()) => {
                                p.new_folder.clear();
                                nav = Some(Some(nd));
                            }
                            Err(e) => p.error = Some(e.to_string()),
                        }
                    }
                });
            }
            ui.horizontal(|ui| {
                let can = p.dir.is_some();
                if ui
                    .add_enabled(can, egui::Button::new("Use this folder"))
                    .clicked()
                {
                    chosen = p.dir.clone();
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });

    if let Some(n) = nav {
        p.go(n);
    }
    if let Some(path) = chosen {
        let target = p.target;
        app.picker = None;
        let s = path.to_string_lossy().into_owned();
        match target {
            Target::EditorAddSource => {
                if let Some(e) = app.editor.as_mut() {
                    e.sources.push(s);
                }
            }
            Target::EditorDest => {
                if let Some(e) = app.editor.as_mut() {
                    e.destination = s;
                }
            }
            Target::RestoreRepo => app.restore.repo = s,
            Target::RestoreTarget => app.restore.target = s,
            Target::MapRoot => app.map.root_path = s,
            Target::LogRepo => app.log_repo = s,
        }
    } else if close {
        app.picker = None;
    }
}

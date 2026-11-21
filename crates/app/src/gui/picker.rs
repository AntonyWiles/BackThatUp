//! Drive and folder picker: drives at the top, then folders, one level at a
//! time. Built in rather than the Windows dialog so it can show free space
//! and works the same everywhere in the app.
//!
//! It opens in place, right under the field it fills ("Browse..." opens and
//! closes it), instead of in a window floating over the app.

use std::path::{Path, PathBuf};

use btu_scan::{drives, human_bytes};
use eframe::egui;

use super::style::{self, icon};

/// Which field the chosen folder goes into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum Target {
    EditorDest,
    RestoreRepo,
    RestoreTarget,
    MapRoot,
    LogRepo,
    /// A folder the open job leaves out.
    JobSkip,
    /// A folder the shared skip list leaves out.
    SharedSkip,
    /// A folder the open job backs up.
    JobSource,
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
    pub fn target(&self) -> Target {
        self.target
    }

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

/// A "Browse..." button that opens or closes the picker for `target`.
pub fn button(slot: &mut Option<Picker>, ui: &mut egui::Ui, target: Target, start: &str) {
    let open = slot.as_ref().is_some_and(|p| p.target == target);
    if ui
        .add(egui::Button::new(style::label(icon::OPEN_FOLDER, "Browse")).selected(open))
        .clicked()
    {
        *slot = if open {
            None
        } else {
            Some(Picker::new(target, start))
        };
    }
}

/// Draw the picker here if it is open for `target`. Returns the folder
/// once one is chosen (the picker then closes).
pub fn inline(slot: &mut Option<Picker>, ui: &mut egui::Ui, target: Target) -> Option<String> {
    let p = slot.as_mut().filter(|p| p.target == target)?;
    let mut chosen: Option<PathBuf> = None;
    let mut close = false;
    let mut nav: Option<Option<PathBuf>> = None;

    style::card_frame().show(ui, |ui| {
        ui.set_max_width(640.0);
        ui.horizontal(|ui| {
            if style::button(ui, icon::DRIVE, "Drives").clicked() {
                nav = Some(None);
            }
            if let Some(d) = &p.dir
                && style::button(ui, icon::UP, "Up").clicked()
            {
                nav = Some(d.parent().map(Path::to_path_buf));
            }
            let r = ui.add(egui::TextEdit::singleline(&mut p.typed).desired_width(360.0));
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
            ui.colored_label(style::RED, e);
        }
        egui::ScrollArea::vertical()
            .id_salt("picker")
            .max_height(220.0)
            .auto_shrink([false, true])
            .show(ui, |ui| match &p.dir {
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
                        if ui
                            .selectable_label(false, style::label(icon::DRIVE, &text))
                            .clicked()
                        {
                            nav = Some(Some(PathBuf::from(&d.root)));
                        }
                    }
                }
                Some(dir) => {
                    if p.folders.is_empty() {
                        ui.weak("(no folders here)");
                    }
                    for f in &p.folders {
                        if ui
                            .selectable_label(false, style::label(icon::FOLDER, f))
                            .clicked()
                        {
                            nav = Some(Some(dir.join(f)));
                        }
                    }
                }
            });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    p.dir.is_some(),
                    egui::Button::new(
                        egui::RichText::new(style::label(icon::CHECK, "Use this folder"))
                            .color(egui::Color32::WHITE),
                    )
                    .fill(style::ACCENT),
                )
                .clicked()
            {
                chosen = p.dir.clone();
            }
            if style::button(ui, icon::CLOSE, "Cancel").clicked() {
                close = true;
            }
            if let Some(dir) = p.dir.clone() {
                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(&mut p.new_folder)
                        .hint_text("new folder name")
                        .desired_width(160.0),
                );
                if ui
                    .add_enabled(
                        !p.new_folder.trim().is_empty(),
                        egui::Button::new(style::label(icon::ADD, "New folder")),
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
            }
        });
    });

    if let Some(n) = nav {
        p.go(n);
    }
    if let Some(path) = chosen {
        *slot = None;
        return Some(path.to_string_lossy().into_owned());
    }
    if close {
        *slot = None;
    }
    None
}

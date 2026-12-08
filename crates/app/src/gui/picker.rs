//! Folder picking. "Browse" buttons open the Windows "Select Folder" dialog
//! (see `folder_dialog`); the chosen folder comes back through `inline`.
//!
//! The built-in drive and folder browser below is kept for the automation
//! API (`picker_open`), which can't drive a native modal dialog.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use btu_scan::{drives, human_bytes};

use super::style::{self, icon};

/// Which field the chosen folder goes into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum Target {
    EditorDest,
    RestoreRepo,
    RestoreTarget,
    /// The folder a restore's .img file goes in.
    RestoreImage,
    MapRoot,
    LogRepo,
    /// A folder the open job leaves out.
    JobSkip,
    /// A folder the shared skip list leaves out.
    SharedSkip,
    /// A folder the open job backs up.
    JobSource,
    /// A git job's git server folder.
    GitServer,
    /// A driver's .inf file (recovery window).
    Driver,
}

impl Target {
    /// Picks a file, not a folder: no "Use this folder".
    fn file_only(self) -> bool {
        self == Target::Driver
    }

    fn lists(self, name: &str) -> bool {
        match self {
            Target::RestoreRepo => super::archive_view::is_backup_file(name),
            Target::Driver => name.to_ascii_lowercase().ends_with(".inf"),
            _ => false,
        }
    }
}

/// Set in the recovery window: WinPE has no shell "Select Folder" dialog
/// (it fails as if cancelled), so every Browse uses the built-in browser.
static BUILT_IN: AtomicBool = AtomicBool::new(false);

pub fn use_built_in() {
    BUILT_IN.store(true, Ordering::Relaxed);
}

pub struct Picker {
    target: Target,
    /// `None`: the list of drives.
    dir: Option<PathBuf>,
    folders: Vec<String>,
    /// Backup (.btu) files in `dir`, listed only when picking a backup.
    files: Vec<String>,
    typed: String,
    new_folder: String,
    error: Option<String>,
    drives: Vec<drives::Drive>,
    /// Set when the Windows dialog already chose a folder.
    chosen: Option<String>,
}

impl Picker {
    pub fn new(target: Target, start: &str) -> Picker {
        let mut p = Picker {
            target,
            dir: None,
            folders: Vec::new(),
            files: Vec::new(),
            typed: String::new(),
            new_folder: String::new(),
            error: None,
            drives: drives::list(),
            chosen: None,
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

    /// Show the Windows folder dialog for `target`. `None` if cancelled.
    pub fn native(target: Target, start: &str) -> Option<Picker> {
        if BUILT_IN.load(Ordering::Relaxed) {
            return Some(Picker::new(target, start));
        }
        let path = super::folder_dialog::pick_folder("Select folder", start)?;
        Some(Picker {
            target,
            dir: None,
            folders: Vec::new(),
            files: Vec::new(),
            typed: String::new(),
            new_folder: String::new(),
            error: None,
            drives: Vec::new(),
            chosen: Some(path.to_string_lossy().into_owned()),
        })
    }

    fn go(&mut self, dir: Option<PathBuf>) {
        self.error = None;
        self.folders.clear();
        self.files.clear();
        if let Some(d) = &dir {
            match std::fs::read_dir(d) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if e.file_type().is_ok_and(|t| t.is_dir()) {
                            self.folders.push(name);
                        } else if self.target.lists(&name) {
                            self.files.push(name);
                        }
                    }
                    self.folders.sort_by_key(|f| f.to_lowercase());
                    self.files.sort_by_key(|f| f.to_lowercase());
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

/// A "Browse..." button that opens the Windows folder dialog for `target`.
/// Picking a backup uses the built-in browser: it also lists .btu files,
/// which a folder dialog can't choose.
pub fn button(slot: &mut Option<Picker>, ui: &mut egui::Ui, target: Target, start: &str) {
    if ui
        .add(egui::Button::new(style::label(icon::OPEN_FOLDER, "Browse")))
        .clicked()
    {
        *slot = if matches!(target, Target::RestoreRepo | Target::Driver) {
            Some(Picker::new(target, start))
        } else {
            Picker::native(target, start)
        };
    }
}

/// Draw the picker here if it is open for `target`. Returns the folder
/// once one is chosen (the picker then closes).
pub fn inline(slot: &mut Option<Picker>, ui: &mut egui::Ui, target: Target) -> Option<String> {
    let p = slot.as_mut().filter(|p| p.target == target)?;
    if let Some(path) = p.chosen.take() {
        *slot = None;
        return Some(path);
    }
    let mut chosen: Option<PathBuf> = None;
    let mut close = false;
    let mut nav: Option<Option<PathBuf>> = None;

    style::card_frame().show(ui, |ui| {
        ui.set_max_width(ui.available_width().min(640.0));
        ui.horizontal(|ui| {
            if style::button(ui, icon::DRIVE, "Drives").clicked() {
                nav = Some(None);
            }
            if let Some(d) = &p.dir
                && style::button(ui, icon::UP, "Up").clicked()
            {
                nav = Some(d.parent().map(Path::to_path_buf));
            }
            let r = ui.add(egui::TextEdit::singleline(&mut p.typed).desired_width((ui.available_width() - 8.0).clamp(120.0, 360.0)));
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
            ui.colored_label(style::RED(), e);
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
                            _ => "Not ready".into(),
                        };
                        let text = format!("{}   {}  ·  {}", d.root, super::drive_words(d), free);
                        if ui
                            .selectable_label(false, style::label(icon::DRIVE, &text))
                            .clicked()
                        {
                            nav = Some(Some(PathBuf::from(&d.root)));
                        }
                    }
                }
                Some(dir) => {
                    if p.folders.is_empty() && p.files.is_empty() {
                        ui.weak("(nothing here)");
                    }
                    for f in &p.folders {
                        if ui
                            .selectable_label(false, style::label(icon::FOLDER, f))
                            .clicked()
                        {
                            nav = Some(Some(dir.join(f)));
                        }
                    }
                    for f in &p.files {
                        if ui
                            .selectable_label(false, style::label(icon::FILE, f))
                            .clicked()
                        {
                            chosen = Some(dir.join(f));
                        }
                    }
                }
            });
        let file_only = p.target.file_only();
        ui.horizontal(|ui| {
            if !file_only
                && ui
                .add_enabled(
                    p.dir.is_some(),
                    egui::Button::new(
                        egui::RichText::new(style::label(icon::CHECK, "Use this folder"))
                            .color(egui::Color32::WHITE),
                    )
                    .fill(style::ACCENT()),
                )
                .clicked()
            {
                chosen = p.dir.clone();
            }
            if style::button(ui, icon::CLOSE, "Cancel").clicked() {
                close = true;
            }
            if let Some(dir) = p.dir.clone().filter(|_| !file_only) {
                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(&mut p.new_folder)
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

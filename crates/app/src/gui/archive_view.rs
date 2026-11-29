//! Restore page for partition backups: one `.btu` file, its versions, the
//! partitions in each and the files inside them, with restore of a file, a
//! folder, everything, a whole partition or a whole disk.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use btu_core::archive::{Archive, Part, Version};
use btu_core::browse::{Browser, Entry};
use btu_core::time;
use btu_scan::human_bytes;
use btu_jobs::newpart::DiskSpace;
use egui::{self, Align2, Color32, FontId, RichText, Sense};

use super::style::{self, ACCENT, ACCENT_BG, AMBER, GREEN, MUTED, icon};
use super::{App, Done, PickTarget, now_secs, picker};

const ROW_H: f32 = 22.0;

/// An open backup file.
pub struct ArchiveView {
    pub path: PathBuf,
    pub file_bytes: u64,
    /// Newest first.
    pub versions: Vec<Version>,
    pub selected: Option<u32>,
    /// Folder being browsed, `\`-separated ("" = top).
    pub cwd: String,
    /// The browsed folder's contents, or why it can't be shown.
    pub entries: Result<Vec<Entry>, String>,
    /// Item chosen for restore ("" = everything).
    pub pick: String,
    /// The part of the selected version shown (an index in its `parts`).
    pub part: usize,
    /// The "Restore partition" panel, when open.
    pub whole: Option<Whole>,
    browser: Option<(u32, usize, Browser)>,
    /// Versions of this file mounted as drives, and when that was read.
    pub mounts: Vec<crate::mount::Record>,
    mounts_read: Option<Instant>,
}

impl ArchiveView {
    pub fn open(path: &Path) -> Result<ArchiveView, String> {
        let a = Archive::open(path).map_err(|e| e.to_string())?;
        let mut versions = a.versions().to_vec();
        versions.reverse();
        let mut v = ArchiveView {
            path: path.to_path_buf(),
            file_bytes: a.file_bytes(),
            selected: None,
            versions,
            cwd: String::new(),
            entries: Ok(Vec::new()),
            pick: String::new(),
            part: 0,
            whole: None,
            browser: None,
            mounts: Vec::new(),
            mounts_read: None,
        };
        if let Some(id) = v.versions.first().map(|v| v.id) {
            v.select(id);
        }
        Ok(v)
    }

    pub fn select(&mut self, id: u32) {
        self.selected = Some(id);
        self.part = self.versions.iter().find(|v| v.id == id).map_or(0, Version::primary);
        self.cwd.clear();
        self.pick.clear();
        self.browser = None;
        self.refresh();
    }

    /// Show part `part` of the selected version.
    pub fn select_part(&mut self, part: usize) {
        self.part = part;
        self.cwd.clear();
        self.pick.clear();
        self.refresh();
    }

    pub fn go(&mut self, dir: &str) {
        self.cwd = dir.to_string();
        self.pick.clear();
        self.refresh();
    }

    /// List the current folder of the selected version.
    pub fn refresh(&mut self) {
        let Some(id) = self.selected else {
            self.entries = Ok(Vec::new());
            return;
        };
        let part = self.part;
        if self.browser.as_ref().is_none_or(|(b, p, _)| *b != id || *p != part) {
            let opened = Archive::open(&self.path)
                .and_then(|a| Browser::open_part(&a, id, part))
                .map_err(|e| e.to_string());
            match opened {
                Ok(b) => self.browser = Some((id, part, b)),
                Err(e) => {
                    self.browser = None;
                    self.entries = Err(e);
                    return;
                }
            }
        }
        let (_, _, b) = self.browser.as_mut().expect("just opened");
        self.entries = b.list(&self.cwd).map_err(|e| e.to_string());
    }

    /// The drive part `part` of version `id` is mounted on (`None`: any).
    pub fn mounted(&self, id: u32, part: Option<usize>) -> Option<&crate::mount::Record> {
        let primary = self.versions.iter().find(|v| v.id == id).map_or(0, Version::primary);
        self.mounts
            .iter()
            .find(|r| r.version == id && part.is_none_or(|p| r.part.unwrap_or(primary) == p))
    }

    /// Read which versions are mounted, at most every two seconds.
    fn read_mounts(&mut self, store: &btu_jobs::Store, now: bool) {
        if now || self.mounts_read.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            self.mounts_read = Some(Instant::now());
            let me = std::fs::canonicalize(&self.path).ok();
            self.mounts = crate::mount::list(store)
                .into_iter()
                .filter(|r| std::fs::canonicalize(&r.file).ok() == me)
                .collect();
        }
    }

    fn version(&self) -> Option<&Version> {
        let id = self.selected?;
        self.versions.iter().find(|v| v.id == id)
    }

    fn child(&self, name: &str) -> String {
        if self.cwd.is_empty() {
            name.to_string()
        } else {
            format!("{}\\{name}", self.cwd)
        }
    }
}

/// Is `p` a partition backup file?
pub fn is_backup_file(p: &str) -> bool {
    Path::new(p.trim())
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(btu_core::archive::EXTENSION))
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let recovery = app.recovery;
    let busy = app.busy();
    let now = now_secs();
    let Some(av) = app.restore.archive.as_mut() else {
        return;
    };
    av.read_mounts(&app.store, false);

    // Middle: the backups in the file.
    let mut select = None;
    let mut check = None;
    egui::Panel::left("archive_versions")
        .default_size(if recovery { 270.0 } else { 340.0 })
        .min_size(220.0)
        .resizable(true)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                style::title(ui, icon::LIBRARY, "Backups");
                style::badge(ui, &av.versions.len().to_string(), MUTED, style::SURFACE2);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!busy, egui::Button::new(style::label(icon::SEARCH, "Full check")))
                        .clicked()
                    {
                        check = Some(true);
                    }
                    if ui
                        .add_enabled(!busy, egui::Button::new(style::label(icon::CHECK, "Quick check")))
                        .clicked()
                    {
                        check = Some(false);
                    }
                });
            });
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}  ·  {}", av.path.display(), human_bytes(av.file_bytes)))
                        .size(11.5)
                        .color(MUTED),
                )
                .truncate(),
            );
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("archive_versions_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for v in &av.versions {
                        let r = style::select_card(ui, av.selected == Some(v.id), |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(time::format(v.time))
                                        .family(style::semibold())
                                        .size(13.0),
                                );
                                ui.label(RichText::new(time::ago(v.time, now)).size(11.5).color(MUTED));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("#{}", v.id))
                                                .monospace()
                                                .size(11.0)
                                                .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "{} · {} added · {}",
                                        human_bytes(v.data_bytes),
                                        human_bytes(v.added_bytes),
                                        contents(v)
                                    ))
                                    .size(11.5)
                                    .color(MUTED),
                                )
                                .truncate(),
                            );
                            ui.horizontal(|ui| {
                                if v.full {
                                    style::badge(ui, "Full", ACCENT, style::SURFACE2);
                                } else {
                                    style::badge(ui, "Incremental", MUTED, style::SURFACE2);
                                }
                                if !v.errors.is_empty() {
                                    style::badge(
                                        ui,
                                        &format!("{} notes", v.errors.len()),
                                        AMBER,
                                        style::SURFACE2,
                                    );
                                }
                                if let Some(m) = av.mounted(v.id, None) {
                                    style::badge(ui, &style::label(icon::DRIVE, &m.letter), GREEN, style::SURFACE2);
                                }
                            });
                        });
                        if r.clicked() {
                            select = Some(v.id);
                        }
                    }
                    if av.versions.is_empty() {
                        ui.label(RichText::new("No backups").color(MUTED));
                    }
                });
        });
    if let Some(id) = select {
        av.select(id);
    }
    if let Some(full) = check {
        let path = av.path.clone();
        check_file(app, ctx, path, full);
        return;
    }
    let Some(v) = av.version().cloned() else {
        return;
    };
    let part_ix = av.part.min(v.parts.len().saturating_sub(1));
    let has_disk = v.whole_disks().next().is_some();

    // Bottom: where to restore to.
    let mut restore: Option<String> = None;
    let mut toggle_whole = false;
    let mut toggle_disk = false;
    let mut drive: Option<DriveAction> = None;
    egui::Panel::bottom("archive_restore_bar")
        .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 8)))
        .show(ui, |ui| {
            // Wraps on screens narrower than 1080p (the recovery ISO's).
            ui.horizontal_wrapped(|ui| {
                // A folder target only for restoring files: a partition or
                // disk restore goes to the disk or .img chosen above.
                let mode = app.restore.archive.as_ref().expect("open").whole.as_ref().map(|w| w.mode);
                if mode.is_none() {
                    ui.label("Restore files to");
                    ui.add(
                        egui::TextEdit::singleline(&mut app.restore.target)
                            .desired_width((ui.available_width() - 100.0).clamp(160.0, 420.0)),
                    );
                    picker::button(&mut app.picker, ui, PickTarget::RestoreTarget, &app.restore.target);
                    ui.add_space(12.0);
                    let av = app.restore.archive.as_ref().expect("open");
                    let what = if av.pick.is_empty() {
                        "everything".to_string()
                    } else {
                        format!("'{}'", av.pick.rsplit('\\').next().unwrap_or(&av.pick))
                    };
                    if style::primary(
                        ui,
                        !busy && !app.restore.target.trim().is_empty(),
                        icon::HISTORY,
                        &format!("Restore {what}"),
                    )
                    .clicked()
                    {
                        restore = Some(av.pick.clone());
                    }
                    ui.add_space(12.0);
                }
                let av = app.restore.archive.as_ref().expect("open");
                if ui
                    .add(
                        egui::Button::new(style::label(icon::DISC, "Restore partition"))
                            .selected(mode.is_some_and(|m| m != WholeMode::Disk)),
                    )
                    .clicked()
                {
                    toggle_whole = true;
                }
                if has_disk
                    && ui
                        .add(
                            egui::Button::new(style::label(icon::DRIVE, "Restore disk"))
                                .selected(mode == Some(WholeMode::Disk)),
                        )
                        .clicked()
                {
                    toggle_disk = true;
                }
                ui.add_space(12.0);
                // WinPE has no iSCSI initiator service to mount with.
                if !recovery {
                match av.mounted(v.id, Some(part_ix)) {
                    Some(m) => {
                        if ui.button(style::label(icon::OPEN_FOLDER, &format!("Open {}", m.letter))).clicked() {
                            drive = Some(DriveAction::Open(m.letter.clone()));
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new(style::label(icon::CLOSE, &format!("Unmount {}", m.letter))))
                            .clicked()
                        {
                            drive = Some(DriveAction::Unmount(m.clone()));
                        }
                    }
                    None => {
                        if ui
                            .add_enabled(!busy, egui::Button::new(style::label(icon::DRIVE, "Mount as drive")))
                            .clicked()
                        {
                            drive = Some(DriveAction::Mount(v.id, part_ix));
                        }
                    }
                }
                }
            });
            if let Some(p) = picker::inline(&mut app.picker, ui, PickTarget::RestoreTarget) {
                app.restore.target = p;
            }
        });

    let elevated = app.prefs.elevated;
    let av = app.restore.archive.as_mut().expect("open");
    if toggle_whole {
        av.whole = match &av.whole {
            Some(w) if w.mode != WholeMode::Disk => None,
            _ => Some(Whole::new(ctx)),
        };
    }
    if toggle_disk {
        av.whole = match &av.whole {
            Some(w) if w.mode == WholeMode::Disk => None,
            _ => Some(Whole::for_disk(ctx, &v)),
        };
    }
    if let Some(p) = parts_bar(ui, &v, part_ix) {
        av.select_part(p);
    }
    let part_ix = av.part.min(v.parts.len().saturating_sub(1));
    partition_line(ui, &v.parts[part_ix]);
    let mut whole_job = None;
    if let Some(w) = av.whole.as_mut() {
        whole_job = whole_panel(w, &v, part_ix, &av.path, elevated, busy, ui);
    } else if let Some(p) = files(av, &v, ui) {
        restore = Some(p);
    }
    if let Some(job) = whole_job {
        start_whole(app, ctx, job);
        return;
    }
    if let Some(d) = drive {
        drive_action(app, ctx, d);
        return;
    }
    if let Some(item) = restore {
        if let Err(e) = start_restore(app, ctx, &item) {
            app.toast(e, false);
        }
    }
}

/// What a version holds: its whole disks, then any other partitions.
pub fn contents(v: &Version) -> String {
    let mut names: Vec<String> = v.whole_disks().map(|d| format!("Disk {}", d.number)).collect();
    for p in &v.parts {
        let on_whole = v.whole_disks().any(|d| d.id.eq_ignore_ascii_case(&p.disk));
        if p.kind == btu_core::archive::PartKind::Volume && !on_whole {
            names.push(p.name());
        }
    }
    names.join(", ")
}

/// The partitions of a version with files in them, to pick one. Shown
/// only when there is more than one. Returns a part picked.
fn parts_bar(ui: &mut egui::Ui, v: &Version, current: usize) -> Option<usize> {
    let vols = v.volumes();
    if vols.len() < 2 {
        return None;
    }
    let mut pick = None;
    ui.horizontal_wrapped(|ui| {
        for i in vols {
            let p = &v.parts[i];
            let text = format!("{}  {}", p.name(), human_bytes(p.total_bytes));
            if ui
                .add(egui::Button::new(style::label(icon::DISC, &text)).selected(i == current))
                .clicked()
                && i != current
            {
                pick = Some(i);
            }
        }
    });
    ui.add_space(4.0);
    pick
}

fn partition_line(ui: &mut egui::Ui, v: &Part) {
    let pi = &v.partition;
    let mut meta = vec![v.name()];
    if !pi.label.is_empty() {
        meta.push(pi.label.clone());
    }
    if !pi.filesystem.is_empty() {
        meta.push(pi.filesystem.clone());
    }
    meta.push(human_bytes(v.total_bytes));
    if let Some(d) = pi.disk_number {
        meta.push(match pi.partition_number {
            Some(n) => format!("Disk {d}, partition {n}"),
            None => format!("Disk {d}"),
        });
    }
    ui.label(RichText::new(style::label(icon::DISC, &meta.join(" · "))).size(11.5).color(MUTED));
}

/// The file list. Returns an item to restore now (right-click Restore).
fn files(av: &mut ArchiveView, v: &Version, ui: &mut egui::Ui) -> Option<String> {
    let mut go: Option<String> = None;
    let mut restore = None;
    ui.horizontal(|ui| {
        let up = ui.add_enabled(!av.cwd.is_empty(), egui::Button::new(icon::UP));
        if up.clicked()
            || (!av.cwd.is_empty()
                && ui.input(|i| i.key_pressed(egui::Key::Backspace))
                && !ui.ctx().egui_wants_keyboard_input())
        {
            go = Some(av.cwd.rsplit_once('\\').map(|(p, _)| p.to_string()).unwrap_or_default());
        }
        ui.spacing_mut().item_spacing.x = 2.0;
        if ui
            .add(egui::Button::new(RichText::new(v.parts[av.part.min(v.parts.len() - 1)].name()).strong()).frame_when_inactive(false))
            .clicked()
        {
            go = Some(String::new());
        }
        let mut acc = String::new();
        for part in av.cwd.split('\\').filter(|p| !p.is_empty()) {
            ui.label(RichText::new("›").color(MUTED));
            if !acc.is_empty() {
                acc.push('\\');
            }
            acc.push_str(part);
            if ui.add(egui::Button::new(part).frame_when_inactive(false)).clicked() {
                go = Some(acc.clone());
            }
        }
    });
    ui.add_space(4.0);

    let entries = match &av.entries {
        Ok(e) => e.clone(),
        Err(e) => {
            ui.colored_label(AMBER, style::label(icon::WARNING, e));
            if let Some(g) = go {
                av.go(&g);
            }
            return None;
        }
    };
    let w = ui.available_width();
    let (size_w, mod_w) = (110.0, 170.0);
    let name_w = (w - size_w - mod_w - 16.0).max(160.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        style::column_head(ui, name_w, "Name", false);
        style::column_head(ui, size_w, "Size", true);
        style::column_head(ui, mod_w, "Modified", false);
    });
    ui.separator();
    if entries.is_empty() {
        ui.label(RichText::new("Empty").color(MUTED));
    }
    let mut pick = None;
    ui.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::vertical()
        .id_salt(("archive_browse", v.id, av.cwd.clone()))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, entries.len(), |ui, range| {
            for (n, e) in entries[range.clone()].iter().enumerate() {
                let path = av.child(&e.name);
                let (r, resp) = ui.allocate_exact_size(egui::vec2(w, ROW_H), Sense::click());
                let p = ui.painter();
                if av.pick == path {
                    p.rect_filled(r, 4, ACCENT_BG);
                } else if resp.hovered() {
                    p.rect_filled(r, 4, style::HOVER);
                } else if (range.start + n) % 2 == 1 {
                    p.rect_filled(r, 0, style::SURFACE);
                }
                let y = r.center().y;
                let x = r.left() + 6.0;
                let (ic, c) = if e.dir { (icon::FOLDER, AMBER) } else { (icon::FILE, MUTED) };
                p.text(egui::pos2(x, y), Align2::LEFT_CENTER, ic, FontId::proportional(13.0), c);
                let name_r = egui::Rect::from_x_y_ranges((x + 22.0)..=(r.left() + name_w - 6.0), r.y_range());
                let name_c = if e.hidden || e.system { MUTED } else { style::TEXT };
                p.with_clip_rect(name_r).text(
                    name_r.left_center(),
                    Align2::LEFT_CENTER,
                    &e.name,
                    FontId::proportional(13.0),
                    name_c,
                );
                if !e.dir {
                    p.text(
                        egui::pos2(r.left() + name_w + size_w - 6.0, y),
                        Align2::RIGHT_CENTER,
                        human_bytes(e.size),
                        FontId::proportional(12.5),
                        MUTED,
                    );
                }
                if e.modified > 0 {
                    p.text(
                        egui::pos2(r.left() + name_w + size_w + 6.0, y),
                        Align2::LEFT_CENTER,
                        time::format(e.modified as u64),
                        FontId::proportional(12.5),
                        MUTED,
                    );
                }
                if resp.clicked() {
                    pick = Some(path.clone());
                }
                if resp.double_clicked() && e.dir {
                    go = Some(path.clone());
                }
                resp.context_menu(|ui| {
                    if ui.button(style::label(icon::HISTORY, "Restore")).clicked() {
                        restore = Some(path.clone());
                        ui.close();
                    }
                    if e.dir && ui.button(style::label(icon::OPEN_FOLDER, "Open")).clicked() {
                        go = Some(path.clone());
                        ui.close();
                    }
                    if ui.button("Copy path").clicked() {
                        ui.ctx().copy_text(format!("{}{path}", v.parts[av.part.min(v.parts.len() - 1)].partition.mount));
                        ui.close();
                    }
                });
            }
        });
    if let Some(p) = pick {
        av.pick = p;
    }
    if let Some(g) = go {
        av.go(&g);
    }
    if let Some(r) = &restore {
        av.pick = r.clone();
    }
    restore
}

/// Copy `item` ("" = everything) of the selected version into the target
/// folder, in the background.
pub fn start_restore(app: &mut App, ctx: &egui::Context, item: &str) -> Result<String, String> {
    let Some(av) = app.restore.archive.as_ref() else {
        return Err("open a backup file first".into());
    };
    let Some(id) = av.selected else {
        return Err("select a backup first".into());
    };
    let target = app.restore.target.trim().to_string();
    if target.is_empty() {
        return Err("choose a folder to restore to".into());
    }
    let path = av.path.clone();
    let part = av.part;
    let item = item.to_string();
    let what = if item.is_empty() {
        "everything".to_string()
    } else {
        format!("'{item}'")
    };
    app.spawn(ctx, format!("Restoring {what}"), None, move |set, cancel| {
        let r = (|| {
            let a = Archive::open(&path).map_err(|e| e.to_string())?;
            let mut b = Browser::open_part(&a, id, part).map_err(|e| e.to_string())?;
            let target = PathBuf::from(&target);
            let st = b
                .copy_out(&item, &target, &mut |s, cur| {
                    if !cancel.load(Ordering::Relaxed) {
                        set(format!("{} files, {}  {cur}", s.files, human_bytes(s.bytes)))
                    }
                })
                .map_err(|e| e.to_string())?;
            let msg = format!(
                "Restored {} files ({}) from backup #{id} to {}",
                st.files,
                human_bytes(st.bytes),
                target.display()
            );
            if st.errors.is_empty() {
                Ok(msg)
            } else {
                Err(format!(
                    "{msg}; {} could not be restored:\n{}",
                    st.errors.len(),
                    st.errors.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
                ))
            }
        })();
        Done::Message(r)
    });
    Ok(format!("restoring {what}"))
}

pub fn check_file(app: &mut App, ctx: &egui::Context, path: PathBuf, full: bool) {
    app.spawn(ctx, if full { "Full check" } else { "Quick check" }, None, move |set, cancel| {
        let r = (|| {
            let a = Archive::open(&path).map_err(|e| e.to_string())?;
            let r = a
                .verify(full, &mut |d, n| {
                    if !cancel.load(Ordering::Relaxed) && (d % 256 == 0 || d == n) {
                        set(format!("{d} of {n} blocks"))
                    }
                })
                .map_err(|e| e.to_string())?;
            let msg = format!("{} backups, {} blocks", r.versions, r.blocks);
            if r.ok() {
                Ok(format!("Check OK: {msg}"))
            } else {
                Err(format!("Check FAILED ({msg}):\n{}", r.problems.join("\n")))
            }
        })();
        Done::Message(r)
    });
}

pub enum DriveAction {
    Mount(u32, usize),
    Open(String),
    Unmount(crate::mount::Record),
}

/// Mount the selected backup as a drive (Windows asks for administrator
/// rights), open it, or unmount it.
pub fn drive_action(app: &mut App, ctx: &egui::Context, d: DriveAction) {
    let Some(av) = app.restore.archive.as_mut() else { return };
    // Read the mounts again as soon as this is done.
    av.mounts_read = None;
    let path = av.path.clone();
    let store = app.store.clone();
    match d {
        DriveAction::Open(letter) => super::restore::explore(format!("{letter}\\")),
        DriveAction::Mount(id, part) => app.spawn(ctx, format!("Mounting backup #{id}"), None, move |_, _| {
            Done::Message(crate::mount::start(&store, &path, id, Some(part), None).map(|r| {
                super::restore::explore(format!("{}\\", r.letter));
                format!("Backup #{id} mounted on {}", r.letter)
            }))
        }),
        DriveAction::Unmount(r) => app.spawn(ctx, format!("Unmounting {}", r.letter), None, move |_, _| {
            Done::Message(crate::mount::stop(&r).map(|()| format!("Unmounted {}", r.letter)))
        }),
    }
}

/// Where a whole-partition restore goes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WholeMode {
    NewPartition,
    Replace,
    ImageFile,
    /// The whole disk, onto a disk or into an image file.
    Disk,
}

type Disks = std::sync::Arc<std::sync::Mutex<Option<Result<Vec<DiskSpace>, String>>>>;

/// The "Restore partition" panel.
pub struct Whole {
    pub mode: WholeMode,
    disks: Disks,
    pub disk: Option<u32>,
    /// New partition size, GiB.
    pub size_gib: f64,
    /// Partition to replace (`F:\`).
    pub replace: String,
    pub img: String,
    /// Disk mode: the backed-up disk to restore (its id).
    pub src_disk: String,
    /// Disk mode: the disk to erase, and set once its button was pressed
    /// (a second press starts).
    pub target_disk: Option<u32>,
    pub armed: bool,
    ctx: egui::Context,
}

impl Whole {
    pub fn new(ctx: &egui::Context) -> Whole {
        let mut w = Whole {
            mode: WholeMode::NewPartition,
            disks: Default::default(),
            disk: None,
            size_gib: 0.0,
            replace: String::new(),
            img: String::new(),
            src_disk: String::new(),
            target_disk: None,
            armed: false,
            ctx: ctx.clone(),
        };
        w.reread();
        w
    }

    /// The panel in disk mode, on the version's first whole disk.
    pub fn for_disk(ctx: &egui::Context, v: &Version) -> Whole {
        let mut w = Whole::new(ctx);
        w.mode = WholeMode::Disk;
        w.src_disk = v.whole_disks().next().map(|d| d.id.clone()).unwrap_or_default();
        w
    }

    /// Read the disks (again: a restore changes them).
    pub fn reread(&mut self) {
        let (d, ctx) = (self.disks.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let r = btu_jobs::newpart::disks();
            *d.lock().expect("disks") = Some(r);
            ctx.request_repaint();
        });
    }
}

const GIB: f64 = (1u64 << 30) as f64;

fn gib(n: u64) -> f64 {
    (n as f64 / GIB * 100.0).round() / 100.0
}

/// The whole-partition (or whole-disk) restore panel. Returns what to
/// start.
fn whole_panel(
    w: &mut Whole,
    ver: &Version,
    part: usize,
    backup_file: &Path,
    elevated: bool,
    busy: bool,
    ui: &mut egui::Ui,
) -> Option<WholeJob> {
    if w.mode == WholeMode::Disk {
        return disk_panel(w, ver, backup_file, elevated, busy, ui);
    }
    let v = &ver.parts[part];
    let mut start = None;
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::DISC, &format!("Restore partition {} · backup #{}", v.name(), ver.id));
        style::segmented(
            ui,
            &mut w.mode,
            &[
                (WholeMode::NewPartition, icon::DRIVE, "New partition"),
                (WholeMode::Replace, icon::DISC, "Replace a partition"),
                (WholeMode::ImageFile, icon::FILE, ".img file"),
            ],
        );
        ui.add_space(8.0);
        if !elevated && w.mode != WholeMode::ImageFile {
            style::badge(
                ui,
                &style::label(icon::WARNING, "Needs administrator rights"),
                Color32::WHITE,
                Color32::from_rgb(130, 88, 22),
            );
            ui.add_space(6.0);
        }
        match w.mode {
            WholeMode::NewPartition => {
                let disks = w.disks.lock().expect("disks").clone();
                match disks {
                    None => {
                        ui.horizontal(|ui| {
                            super::busy_marker(ui);
                            ui.label(RichText::new("Reading disks").color(MUTED));
                        });
                    }
                    Some(Err(e)) => {
                        ui.colored_label(AMBER, style::label(icon::WARNING, &e));
                    }
                    Some(Ok(disks)) => {
                        for d in &disks {
                            let range = btu_jobs::newpart::size_range(v, d.free);
                            let usable = range.is_some() && !d.readonly && !d.offline;
                            let r = style::select_card(ui, w.disk == Some(d.number), |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(icon::DRIVE).color(if usable { ACCENT } else { MUTED }));
                                    ui.label(
                                        RichText::new(format!("Disk {}", d.number))
                                            .family(style::semibold())
                                            .size(13.0),
                                    );
                                    ui.label(RichText::new(&d.name).color(MUTED));
                                    ui.label(
                                        RichText::new(format!("{} · {} · {}", human_bytes(d.size), d.style, d.bus))
                                            .size(11.5)
                                            .color(MUTED),
                                    );
                                    if d.system {
                                        style::badge(ui, "Windows", MUTED, style::SURFACE2);
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        let c = if usable { style::TEXT } else { AMBER };
                                        ui.label(RichText::new(format!("{} free", human_bytes(d.free))).color(c));
                                    });
                                });
                            });
                            if r.clicked() && usable {
                                w.disk = Some(d.number);
                                if let Some((min, max)) = range {
                                    w.size_gib = gib(v.total_bytes).clamp(gib(min), gib(max));
                                }
                            }
                        }
                        let chosen = w.disk.and_then(|n| disks.iter().find(|d| d.number == n));
                        if let Some(d) = chosen
                            && let Some((min, max)) = btu_jobs::newpart::size_range(v, d.free)
                        {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.label("Size");
                                ui.add(
                                    egui::DragValue::new(&mut w.size_gib)
                                        .range(gib(min)..=gib(max))
                                        .speed(0.5)
                                        .fixed_decimals(2),
                                );
                                ui.label(RichText::new(format!("GiB  ({} – {})", human_bytes(min), human_bytes(max))).color(MUTED));
                                if ui.button("Original size").clicked() {
                                    w.size_gib = gib(v.total_bytes).clamp(gib(min), gib(max));
                                }
                                if ui.button("All free space").clicked() {
                                    w.size_gib = gib(max);
                                }
                            });
                            ui.add_space(8.0);
                            // The size box shows GiB to two places: when it still
                            // says the original size, use the original exactly.
                            let size = if w.size_gib == gib(v.total_bytes) {
                                v.total_bytes
                            } else {
                                ((w.size_gib * GIB) as u64).clamp(min, max)
                            };
                            if style::primary(
                                ui,
                                elevated && !busy,
                                icon::HISTORY,
                                &format!("Create {} partition on disk {} and restore", human_bytes(size), d.number),
                            )
                            .clicked()
                            {
                                start = Some(WholeJob::New { disk: d.number, size });
                            }
                        }
                    }
                }
            }
            WholeMode::Replace => {
                let file = backup_file.to_string_lossy().to_ascii_uppercase();
                let parts: Vec<_> = btu_scan::partitions::list()
                    .into_iter()
                    .filter(|p| p.lettered() && !p.is_system && !file.starts_with(&p.root.to_ascii_uppercase()))
                    .collect();
                for p in &parts {
                    let fits = p.size >= v.total_bytes;
                    let r = style::select_card(ui, w.replace.eq_ignore_ascii_case(&p.root), |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::DISC).color(if fits { ACCENT } else { MUTED }));
                            ui.label(RichText::new(p.name()).family(style::semibold()).size(13.0));
                            ui.label(RichText::new(p.location()).size(11.5).color(MUTED));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let c = if fits { style::TEXT } else { AMBER };
                                ui.label(RichText::new(human_bytes(p.size)).color(c));
                            });
                        });
                    });
                    if r.clicked() && fits {
                        w.replace = p.root.clone();
                    }
                }
                if parts.is_empty() {
                    ui.label(RichText::new("No partitions").color(MUTED));
                }
                if !w.replace.is_empty() {
                    ui.add_space(8.0);
                    if style::primary(
                        ui,
                        elevated && !busy,
                        icon::WARNING,
                        &format!("Erase {} and restore", w.replace),
                    )
                    .clicked()
                    {
                        start = Some(WholeJob::Replace { root: w.replace.clone() });
                    }
                }
            }
            WholeMode::ImageFile => {
                ui.horizontal(|ui| {
                    ui.label("File");
                    ui.add(
                        egui::TextEdit::singleline(&mut w.img)
                            .desired_width((ui.available_width() - 220.0).clamp(160.0, 460.0)),
                    );
                });
                ui.add_space(8.0);
                if style::primary(ui, !busy && !w.img.trim().is_empty(), icon::HISTORY, "Write .img file")
                    .clicked()
                {
                    start = Some(WholeJob::Image { file: PathBuf::from(w.img.trim()) });
                }
            }
            WholeMode::Disk => {}
        }
    });
    start
}

/// The whole-disk restore panel.
fn disk_panel(
    w: &mut Whole,
    v: &Version,
    backup_file: &Path,
    elevated: bool,
    busy: bool,
    ui: &mut egui::Ui,
) -> Option<WholeJob> {
    let mut start = None;
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        let whole: Vec<_> = v.whole_disks().cloned().collect();
        let Some(src) = whole.iter().find(|d| d.id == w.src_disk).or(whole.first()).cloned() else {
            return;
        };
        w.src_disk = src.id.clone();
        style::title(
            ui,
            icon::DRIVE,
            &format!("Restore disk {} · {} · {} · backup #{}", src.number, src.style, human_bytes(src.size), v.id),
        );
        if whole.len() > 1 {
            ui.horizontal(|ui| {
                for d in &whole {
                    let text = format!("Disk {}  {}", d.number, human_bytes(d.size));
                    if ui.add(egui::Button::new(text).selected(d.id == w.src_disk)).clicked() {
                        w.src_disk = d.id.clone();
                        w.target_disk = None;
                        w.armed = false;
                    }
                }
            });
        }
        ui.add_space(6.0);
        if !elevated {
            style::badge(
                ui,
                &style::label(icon::WARNING, "Needs administrator rights"),
                Color32::WHITE,
                Color32::from_rgb(130, 88, 22),
            );
            ui.add_space(6.0);
        }
        let file_disk = btu_scan::partitions::normalize_root(backup_file.to_string_lossy().get(..3).unwrap_or(""))
            .and_then(|r| btu_scan::partitions::inspect(&r))
            .and_then(|p| p.disk_number);
        let disks = w.disks.lock().expect("disks").clone();
        match disks {
            None => {
                ui.horizontal(|ui| {
                    super::busy_marker(ui);
                    ui.label(RichText::new("Reading disks").color(MUTED));
                });
            }
            Some(Err(e)) => {
                ui.colored_label(AMBER, style::label(icon::WARNING, &e));
            }
            Some(Ok(disks)) => {
                for d in &disks {
                    let sector = if d.sector == 0 { src.sector_size } else { d.sector };
                    let why = if d.system {
                        Some("Windows".to_string())
                    } else if file_disk == Some(d.number) {
                        Some("Backup file".to_string())
                    } else if d.readonly {
                        Some("Read-only".to_string())
                    } else {
                        btu_core::disk::unfit(&src, d.size, sector).map(|_| "Too small".to_string())
                    };
                    let r = style::select_card(ui, w.target_disk == Some(d.number), |ui| {
                        ui.horizontal(|ui| {
                            let ok = why.is_none();
                            ui.label(RichText::new(icon::DRIVE).color(if ok { ACCENT } else { MUTED }));
                            ui.label(RichText::new(format!("Disk {}", d.number)).family(style::semibold()).size(13.0));
                            ui.label(RichText::new(&d.name).color(MUTED));
                            ui.label(
                                RichText::new(format!("{} · {} · {}", human_bytes(d.size), d.style, d.bus))
                                    .size(11.5)
                                    .color(MUTED),
                            );
                            if let Some(why) = &why {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(RichText::new(why).color(AMBER));
                                });
                            }
                        });
                    });
                    if r.clicked() && why.is_none() && w.target_disk != Some(d.number) {
                        w.target_disk = Some(d.number);
                        w.armed = false;
                    }
                }
                if let Some(n) = w.target_disk {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let text = if w.armed {
                            format!("Confirm: erase disk {n} and restore")
                        } else {
                            format!("Erase disk {n} and restore")
                        };
                        if style::primary(ui, elevated && !busy, icon::WARNING, &text).clicked() {
                            if w.armed {
                                start = Some(WholeJob::Disk { disk: w.src_disk.clone(), target: n });
                                w.armed = false;
                            } else {
                                w.armed = true;
                            }
                        }
                        if w.armed && ui.button(style::label(icon::CLOSE, "Cancel")).clicked() {
                            w.armed = false;
                        }
                    });
                }
            }
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(".img file");
            ui.add(egui::TextEdit::singleline(&mut w.img).desired_width((ui.available_width() - 220.0).clamp(160.0, 460.0)));
            if style::primary(ui, !busy && !w.img.trim().is_empty(), icon::FILE, "Write disk image").clicked() {
                start = Some(WholeJob::DiskImage { disk: w.src_disk.clone(), file: PathBuf::from(w.img.trim()) });
            }
        });
    });
    start
}

/// A whole-partition or whole-disk restore to start.
pub enum WholeJob {
    New { disk: u32, size: u64 },
    Replace { root: String },
    Image { file: PathBuf },
    Disk { disk: String, target: u32 },
    DiskImage { disk: String, file: PathBuf },
}

/// Restore a whole disk of the selected backup (control API).
pub fn start_disk(app: &mut App, ctx: &egui::Context, job: WholeJob) {
    start_whole(app, ctx, job);
}

/// Restore the selected backup as a new partition (control API).
pub fn start_new_partition(app: &mut App, ctx: &egui::Context, disk: u32, size: u64) {
    start_whole(app, ctx, WholeJob::New { disk, size });
}

/// Restore the selected backup over a partition (control API).
pub fn start_over(app: &mut App, ctx: &egui::Context, root: String) {
    start_whole(app, ctx, WholeJob::Replace { root });
}

/// Write the selected backup to a new `.img` file (control API).
pub fn start_image(app: &mut App, ctx: &egui::Context, file: PathBuf) {
    start_whole(app, ctx, WholeJob::Image { file });
}

fn start_whole(app: &mut App, ctx: &egui::Context, job: WholeJob) {
    let Some(av) = app.restore.archive.as_ref() else { return };
    let Some(id) = av.selected else { return };
    let path = av.path.clone();
    let part = av.part;
    let title = match &job {
        WholeJob::New { disk, size } => format!("Restoring to a new {} partition on disk {disk}", human_bytes(*size)),
        WholeJob::Replace { root } => format!("Restoring over {root}"),
        WholeJob::Image { file } | WholeJob::DiskImage { file, .. } => format!("Writing {}", file.display()),
        WholeJob::Disk { target, .. } => format!("Restoring disk {target}"),
    };
    app.spawn(ctx, title, None, move |set, _| {
        let mut say = |m: &str| set(m.to_string());
        let r = match job {
            WholeJob::New { disk, size } => btu_jobs::newpart::restore_to_new_partition(&path, id, part, disk, size, &mut say)
                .map(|at| format!("Restored backup #{id} to {at}")),
            WholeJob::Replace { root } => btu_jobs::newpart::restore_over_partition(&path, id, part, &root, &mut say)
                .map(|at| format!("Restored backup #{id} over {at}")),
            WholeJob::Disk { disk, target } => btu_jobs::newpart::restore_whole_disk(&path, id, &disk, target, &mut say)
                .map(|at| format!("Restored backup #{id} to {at}")),
            WholeJob::DiskImage { disk, file } => btu_jobs::newpart::restore_disk_to_image(&path, id, &disk, &file, &mut say)
                .map(|at| format!("Restored backup #{id} to {at}")),
            WholeJob::Image { file } => (|| {
                let a = Archive::open(&path).map_err(|e| e.to_string())?;
                let mut src = a.part_reader(id, part).map_err(|e| e.to_string())?;
                btu_core::partition::write_blocks_to_file(&mut src, &file, &mut |s| {
                    say(&format!("{} of {} written", human_bytes(s.bytes_written), human_bytes(s.total_bytes)))
                })
                .map_err(|e| e.to_string())?;
                Ok(format!("Wrote backup #{id} to {}", file.display()))
            })(),
        };
        Done::Message(r)
    });
}

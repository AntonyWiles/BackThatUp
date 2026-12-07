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
use btu_core::disk::Placement;
use btu_jobs::newpart::{DiskSpace, Layout};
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
    /// Recovery: the disk and partition view was opened once.
    pub view_set: bool,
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
            // Where the single file is or would be, whichever file of a
            // split backup was opened: the same archive either way.
            path: a.path().to_path_buf(),
            file_bytes: a.file_bytes(),
            selected: None,
            versions,
            cwd: String::new(),
            entries: Ok(Vec::new()),
            pick: String::new(),
            part: 0,
            whole: None,
            view_set: false,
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
                style::badge(ui, &av.versions.len().to_string(), MUTED(), style::SURFACE2());
            });
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new(style::label(icon::CHECK, "Quick check")))
                    .clicked()
                {
                    check = Some(false);
                }
                if ui
                    .add_enabled(!busy, egui::Button::new(style::label(icon::SEARCH, "Full check")))
                    .clicked()
                {
                    check = Some(true);
                }
            });
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}  ·  {}", av.path.display(), human_bytes(av.file_bytes)))
                        .size(11.5)
                        .color(MUTED()),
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
                                ui.label(RichText::new(time::ago(v.time, now)).size(11.5).color(MUTED()));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("#{}", v.id))
                                                .monospace()
                                                .size(11.0)
                                                .color(MUTED()),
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
                                    .color(MUTED()),
                                )
                                .truncate(),
                            );
                            ui.horizontal(|ui| {
                                if v.full {
                                    style::badge(ui, "Full", ACCENT(), style::SURFACE2());
                                } else {
                                    style::badge(ui, "Incremental", MUTED(), style::SURFACE2());
                                }
                                if !v.errors.is_empty() {
                                    style::badge(
                                        ui,
                                        &format!("{} notes", v.errors.len()),
                                        AMBER(),
                                        style::SURFACE2(),
                                    );
                                }
                                if let Some(m) = av.mounted(v.id, None) {
                                    style::badge(ui, &style::label(icon::DRIVE, &m.letter), GREEN(), style::SURFACE2());
                                }
                            });
                        });
                        if r.clicked() {
                            select = Some(v.id);
                        }
                    }
                    if av.versions.is_empty() {
                        ui.label(RichText::new("No backups").color(MUTED()));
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
    // Recovery opens on the disk and partition restore: that is what it is for.
    if recovery && !av.view_set {
        av.view_set = true;
        av.whole = Some(if has_disk { Whole::for_disk(ctx, &v) } else { Whole::new(ctx) });
    }

    // Top: restore files, or restore a whole disk or partition.
    let (mut to_files, mut to_whole) = (false, false);
    ui.horizontal(|ui| {
        if ui
            .add(egui::Button::new(style::label(icon::FOLDER, "Files and folders")).selected(av.whole.is_none()))
            .clicked()
        {
            to_files = true;
        }
        if ui
            .add(egui::Button::new(style::label(icon::DRIVE, "Disk or partition")).selected(av.whole.is_some()))
            .clicked()
        {
            to_whole = true;
        }
    });
    ui.add_space(4.0);
    if to_files {
        av.whole = None;
    }
    if to_whole && av.whole.is_none() {
        av.whole = Some(if has_disk { Whole::for_disk(ctx, &v) } else { Whole::new(ctx) });
    }
    let whole_on = av.whole.is_some();

    // Bottom, for files: the folder they go to.
    let mut restore: Option<String> = None;
    let mut drive: Option<DriveAction> = None;
    let verify_was = super::prefs::verify_restore(app);
    let mut verify = verify_was;
    if !whole_on {
        egui::Panel::bottom("archive_restore_bar")
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 8)))
            .show(ui, |ui| {
                // Wraps on screens narrower than 1080p (the recovery ISO's).
                ui.horizontal_wrapped(|ui| {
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
                    ui.checkbox(&mut verify, "Verify");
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
                    // WinPE has no iSCSI initiator service to mount with.
                    if !recovery {
                        match av.mounted(v.id, Some(part_ix)) {
                            Some(m) => {
                                if ui.button(style::label(icon::OPEN_FOLDER, &format!("Open {}", m.letter))).clicked() {
                                    drive = Some(DriveAction::Open(m.letter.clone()));
                                }
                                if ui
                                    .add_enabled(
                                        !busy,
                                        egui::Button::new(style::label(icon::CLOSE, &format!("Unmount {}", m.letter))),
                                    )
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
    }

    let elevated = app.prefs.elevated;
    let av = app.restore.archive.as_mut().expect("open");
    let mut whole_job = None;
    if let Some(w) = av.whole.as_mut() {
        let (job, pick) = whole_panel(w, &v, part_ix, &av.path, elevated, busy, &mut verify, &mut app.picker, ui);
        whole_job = job;
        if let Some(p) = pick {
            av.select_part(p);
        }
    } else {
        if let Some(p) = parts_bar(ui, &v, part_ix) {
            av.select_part(p);
        }
        let part_ix = av.part.min(v.parts.len().saturating_sub(1));
        partition_line(ui, &v.parts[part_ix]);
        if let Some(p) = files(av, &v, ui) {
            restore = Some(p);
        }
    }
    super::prefs::keep_verify_restore(app, verify_was, verify);
    if let Some(job) = whole_job {
        start_whole(app, ctx, job);
        return;
    }
    if let Some(d) = drive {
        drive_action(app, ctx, d);
        return;
    }
    if let Some(item) = restore
        && let Err(e) = start_restore(app, ctx, &item) {
            app.toast(e, false);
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
    ui.label(RichText::new(style::label(icon::DISC, &meta.join(" · "))).size(11.5).color(MUTED()));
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
            ui.label(RichText::new("›").color(MUTED()));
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
            ui.colored_label(AMBER(), style::label(icon::WARNING, e));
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
        ui.label(RichText::new("Empty").color(MUTED()));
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
                    p.rect_filled(r, 4, ACCENT_BG());
                } else if resp.hovered() {
                    p.rect_filled(r, 4, style::HOVER());
                } else if (range.start + n) % 2 == 1 {
                    p.rect_filled(r, 0, style::SURFACE());
                }
                let y = r.center().y;
                let x = r.left() + 6.0;
                let (ic, c) = if e.dir { (icon::FOLDER, AMBER()) } else { (icon::FILE, MUTED()) };
                p.text(egui::pos2(x, y), Align2::LEFT_CENTER, ic, FontId::proportional(13.0), c);
                let name_r = egui::Rect::from_x_y_ranges((x + 22.0)..=(r.left() + name_w - 6.0), r.y_range());
                let name_c = if e.hidden || e.system { MUTED() } else { style::TEXT() };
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
                        MUTED(),
                    );
                }
                if e.modified > 0 {
                    p.text(
                        egui::pos2(r.left() + name_w + size_w + 6.0, y),
                        Align2::LEFT_CENTER,
                        time::format(e.modified as u64),
                        FontId::proportional(12.5),
                        MUTED(),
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
    let verify = super::prefs::verify_restore(app);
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
                .copy_out(&item, &target, verify, &mut |s, cur| {
                    if !cancel.load(Ordering::Relaxed) {
                        set(format!("{} files, {}  {cur}", s.files, human_bytes(s.bytes)))
                    }
                })
                .map_err(|e| e.to_string())?;
            let msg = format!(
                "Restored {} files ({}) from backup #{id} to {}{}",
                st.files,
                human_bytes(st.bytes),
                target.display(),
                if verify { format!(", {} verified", st.verified) } else { String::new() }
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

/// What a whole restore restores: one partition, or a whole disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WholeMode {
    Partition,
    Disk,
}

/// Where it goes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Sel {
    /// Over this partition (its root: `F:\` or a volume GUID path).
    Over(String),
    /// A new partition in this disk's free space.
    New(u32),
    /// Over this whole disk.
    Disk(u32),
    /// Into a new .img file.
    Image,
}

type Disks = std::sync::Arc<std::sync::Mutex<Option<Result<Vec<DiskSpace>, String>>>>;
type Parts = std::sync::Arc<std::sync::Mutex<Vec<btu_scan::partitions::Partition>>>;

/// The disk and partition restore view.
pub struct Whole {
    pub mode: WholeMode,
    disks: Disks,
    /// Every partition on this machine, lettered or not.
    parts: Parts,
    pub sel: Option<Sel>,
    /// New partition size, GiB.
    pub size_gib: f64,
    pub img: String,
    /// Disk mode: the backed-up disk to restore (its id).
    pub src_disk: String,
    /// Set once an erase button was pressed (a second press starts).
    pub armed: bool,
    /// Disk mode: where each partition goes on the target disk, and the
    /// backed-up disk and target disk it is for.
    pub layout: Vec<Placement>,
    layout_for: Option<(String, u32)>,
    ctx: egui::Context,
}

impl Whole {
    pub fn new(ctx: &egui::Context) -> Whole {
        let mut w = Whole {
            mode: WholeMode::Partition,
            disks: Default::default(),
            parts: Default::default(),
            sel: None,
            size_gib: 0.0,
            img: String::new(),
            src_disk: String::new(),
            armed: false,
            layout: Vec::new(),
            layout_for: None,
            ctx: ctx.clone(),
        };
        w.reread();
        w
    }

    /// The view on the version's first whole disk.
    pub fn for_disk(ctx: &egui::Context, v: &Version) -> Whole {
        let mut w = Whole::new(ctx);
        w.mode = WholeMode::Disk;
        w.src_disk = v.whole_disks().next().map(|d| d.id.clone()).unwrap_or_default();
        w
    }

    /// Read the disks and partitions (again: a restore changes them).
    pub fn reread(&mut self) {
        let (d, p, ctx) = (self.disks.clone(), self.parts.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let parts = btu_scan::partitions::list();
            let disks = btu_jobs::newpart::disks();
            *p.lock().expect("parts") = parts;
            *d.lock().expect("disks") = Some(disks);
            ctx.request_repaint();
        });
    }

    fn choose(&mut self, s: Sel) {
        if self.sel.as_ref() != Some(&s) {
            self.sel = Some(s);
            self.armed = false;
        }
    }
}

const GIB: f64 = (1u64 << 30) as f64;
const MIB: u64 = 1 << 20;

fn gib(n: u64) -> f64 {
    (n as f64 / GIB * 100.0).round() / 100.0
}

/// One line of the target list: icon, name, details, and on the right
/// either why it can't be used or what picking it does. Returns true when
/// picked.
fn target_row(ui: &mut egui::Ui, selected: bool, ic: &str, name: &str, meta: &str, right: Result<&str, &str>) -> bool {
    let (text, usable) = match right {
        Ok(t) => (t, true),
        Err(t) => (t, false),
    };
    target_row_as(ui, selected, ic, name, meta, text, usable, !usable)
}

/// [`target_row`] with the note on the right in amber (`warn`) even when
/// the row can be picked.
#[allow(clippy::too_many_arguments)]
fn target_row_as(
    ui: &mut egui::Ui,
    selected: bool,
    ic: &str,
    name: &str,
    meta: &str,
    text: &str,
    usable: bool,
    warn: bool,
) -> bool {
    let r = style::select_card(ui, selected, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let color = if warn {
                    AMBER()
                } else if selected {
                    style::TEXT()
                } else {
                    MUTED()
                };
                ui.label(RichText::new(text).size(11.5).color(color));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(RichText::new(ic).color(if usable { ACCENT() } else { MUTED() }));
                    ui.label(RichText::new(name).family(style::semibold()).size(13.0));
                    ui.add(egui::Label::new(RichText::new(meta).size(11.5).color(MUTED())).truncate());
                });
            });
        });
    });
    r.clicked() && usable
}

fn part_meta(p: &btu_scan::partitions::Partition) -> String {
    let mut m = Vec::new();
    if p.lettered() && p.role != btu_scan::partitions::Role::Data {
        m.push(p.role.label().to_string());
    }
    if !p.label.is_empty() {
        m.push(p.label.clone());
    }
    if !p.filesystem.is_empty() {
        m.push(p.filesystem.clone());
    }
    m.push(human_bytes(p.size));
    if let Some(u) = p.used() {
        m.push(format!("{} used", human_bytes(u)));
    }
    m.join(" · ")
}

/// The disk and partition restore view: what to restore, every disk and
/// partition on this machine to restore it to, and an .img file. Returns
/// what to start, and a backed-up partition picked as the source.
#[allow(clippy::too_many_arguments)]
fn whole_panel(
    w: &mut Whole,
    ver: &Version,
    part: usize,
    backup_file: &Path,
    elevated: bool,
    busy: bool,
    verify: &mut bool,
    pick: &mut Option<picker::Picker>,
    ui: &mut egui::Ui,
) -> (Option<WholeJob>, Option<usize>) {
    use btu_scan::partitions::Role;
    let mut start = None;
    let mut new_part = None;

    // What to restore.
    let whole: Vec<_> = ver.whole_disks().cloned().collect();
    if w.mode == WholeMode::Disk && !whole.iter().any(|d| d.id == w.src_disk) {
        match whole.first() {
            Some(d) => w.src_disk = d.id.clone(),
            None => w.mode = WholeMode::Partition,
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Restore").family(style::semibold()));
        for d in &whole {
            let on = w.mode == WholeMode::Disk && w.src_disk == d.id;
            let text = format!("Disk {} · whole disk · {}", d.number, human_bytes(d.size));
            if ui.add(egui::Button::new(style::label(icon::DRIVE, &text)).selected(on)).clicked() && !on {
                w.mode = WholeMode::Disk;
                w.src_disk = d.id.clone();
                w.sel = None;
                w.armed = false;
            }
        }
        for i in ver.volumes() {
            let p = &ver.parts[i];
            let on = w.mode == WholeMode::Partition && i == part;
            let text = format!("{} · {}", p.name(), human_bytes(p.total_bytes));
            if ui.add(egui::Button::new(style::label(icon::DISC, &text)).selected(on)).clicked() && !on {
                w.mode = WholeMode::Partition;
                w.src_disk.clear();
                w.sel = None;
                w.armed = false;
                new_part = Some(i);
            }
        }
    });
    let part = new_part.unwrap_or(part);
    let src_part = &ver.parts[part];
    let src_disk = whole.iter().find(|d| w.mode == WholeMode::Disk && d.id == w.src_disk).cloned();
    let src_name = match &src_disk {
        Some(d) => format!("disk {}", d.number),
        None => src_part.name(),
    };
    if !elevated {
        ui.add_space(4.0);
        style::badge(
            ui,
            &style::label(icon::WARNING, "Needs administrator rights"),
            Color32::WHITE,
            Color32::from_rgb(130, 88, 22),
        );
    }
    ui.add_space(6.0);

    let file = backup_file.to_string_lossy().to_string();
    let file_root = btu_scan::partitions::normalize_root(file.get(..3).unwrap_or(""));
    let parts = w.parts.lock().expect("parts").clone();
    let file_disk = file_root
        .as_ref()
        .and_then(|r| parts.iter().find(|p| p.root.eq_ignore_ascii_case(r)))
        .and_then(|p| p.disk_number);
    let disks = w.disks.lock().expect("disks").clone();

    // Bottom: the chosen target and the button that starts.
    egui::Panel::bottom("whole_confirm")
        .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 8)))
        .show(ui, |ui| {
            let disk_of = |n: u32| {
                disks
                    .as_ref()
                    .and_then(|d| d.as_ref().ok())
                    .and_then(|d| d.iter().find(|d| d.number == n))
                    .cloned()
            };
            if w.sel.is_some() {
                ui.checkbox(verify, "Verify");
                ui.add_space(4.0);
            }
            match w.sel.clone() {
                None => {}
                Some(Sel::Over(root)) => {
                    let target = parts.iter().find(|p| p.root.eq_ignore_ascii_case(&root));
                    let name = target.map_or(root.clone(), |p| p.name());
                    if let Some(t) = target {
                        let how = if t.size < src_part.total_bytes {
                            format!("{} will be shrunk to {} to fit", src_part.name(), human_bytes(t.size))
                        } else if t.size > src_part.total_bytes + MIB && btu_core::disk::can_resize(src_part) {
                            format!("{} will be grown to {} to fill it", src_part.name(), human_bytes(t.size))
                        } else {
                            String::new()
                        };
                        if !how.is_empty() {
                            ui.label(RichText::new(how).color(MUTED()));
                            ui.add_space(4.0);
                        }
                    }
                    let text = if w.armed {
                        format!("Confirm: erase {name} and restore {src_name}")
                    } else {
                        format!("Erase {name} and restore {src_name} to it")
                    };
                    ui.horizontal_wrapped(|ui| {
                        if style::primary(ui, elevated && !busy, icon::WARNING, &text).clicked() {
                            if w.armed {
                                start = Some(WholeJob::Replace { root: root.clone() });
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
                Some(Sel::New(n)) => {
                    if let Some(d) = disk_of(n)
                        && let Some((min, max)) = btu_jobs::newpart::size_range(src_part, d.free)
                    {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Size");
                            ui.add(
                                egui::DragValue::new(&mut w.size_gib)
                                    .range(gib(min)..=gib(max))
                                    .speed(0.5)
                                    .fixed_decimals(2),
                            );
                            ui.label(
                                RichText::new(format!("GiB  ({} – {})", human_bytes(min), human_bytes(max))).color(MUTED()),
                            );
                            if ui.button("Smallest").clicked() {
                                w.size_gib = gib(min);
                            }
                            if ui.button("Original size").clicked() {
                                w.size_gib = gib(src_part.total_bytes).clamp(gib(min), gib(max));
                            }
                            if ui.button("All free space").clicked() {
                                w.size_gib = gib(max);
                            }
                        });
                        ui.add_space(6.0);
                        // The size box shows GiB to two places: when it still
                        // says the original size, use the original exactly.
                        let size = if w.size_gib == gib(src_part.total_bytes) {
                            src_part.total_bytes
                        } else {
                            ((w.size_gib * GIB) as u64).clamp(min, max)
                        };
                        if style::primary(
                            ui,
                            elevated && !busy,
                            icon::HISTORY,
                            &format!("Create a {} partition on disk {n} and restore {src_name}", human_bytes(size)),
                        )
                        .clicked()
                        {
                            start = Some(WholeJob::New { disk: n, size });
                        }
                    }
                }
                Some(Sel::Disk(n)) => {
                    let mut why = None;
                    if let (Some(src), Some(d)) = (&src_disk, disk_of(n)) {
                        why = layout_editor(ui, w, ver, src, &d);
                        ui.add_space(6.0);
                    }
                    let what = disk_of(n)
                        .map_or(format!("disk {n}"), |d| format!("disk {n} ({}, {})", d.name, human_bytes(d.size)));
                    let text = if w.armed {
                        format!("Confirm: erase {what} and restore {src_name}")
                    } else {
                        format!("Erase {what} and restore {src_name} to it")
                    };
                    ui.horizontal_wrapped(|ui| {
                        if style::primary(ui, elevated && !busy && why.is_none(), icon::WARNING, &text).clicked() {
                            if w.armed {
                                start = Some(WholeJob::Disk {
                                    disk: w.src_disk.clone(),
                                    target: n,
                                    layout: Layout::Exact(w.layout.clone()),
                                });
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
                Some(Sel::Image) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(".img file");
                        ui.add(
                            egui::TextEdit::singleline(&mut w.img)
                                .desired_width((ui.available_width() - 100.0).clamp(160.0, 460.0)),
                        );
                        picker::button(pick, ui, PickTarget::RestoreImage, &w.img);
                    });
                    if let Some(dir) = picker::inline(pick, ui, PickTarget::RestoreImage) {
                        let name = match &src_disk {
                            Some(d) => format!("disk{}.img", d.number),
                            None => format!("{}.img", src_part.name().replace([':', '\\', ',', ' '], "")),
                        };
                        w.img = PathBuf::from(dir).join(name).to_string_lossy().into_owned();
                    }
                    ui.add_space(6.0);
                    if style::primary(
                        ui,
                        !busy && !w.img.trim().is_empty(),
                        icon::FILE,
                        &format!("Write {src_name} to the .img file"),
                    )
                    .clicked()
                    {
                        let file = PathBuf::from(w.img.trim());
                        start = Some(match &src_disk {
                            Some(_) => WholeJob::DiskImage { disk: w.src_disk.clone(), file },
                            None => WholeJob::Image { file },
                        });
                    }
                }
            }
        });

    // Where to: every disk with its partitions and free space, then .img.
    ui.label(RichText::new("To").family(style::semibold()));
    egui::ScrollArea::vertical()
        .id_salt("whole_targets")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            match &disks {
                None => {
                    ui.horizontal(|ui| {
                        super::busy_marker(ui);
                        ui.label(RichText::new("Reading disks").color(MUTED()));
                    });
                }
                Some(Err(e)) => {
                    ui.colored_label(AMBER(), style::label(icon::WARNING, e));
                }
                Some(Ok(disks)) => {
                    for d in disks {
                        let mut facts = vec![human_bytes(d.size), d.style.clone(), d.bus.clone()];
                        facts.retain(|b| !b.is_empty());
                        let meta = format!("{} · {}", d.name, facts.join(" · "));
                        let disk_why = if d.offline {
                            Some("Offline")
                        } else if d.readonly {
                            Some("Read-only")
                        } else if d.system {
                            Some("Windows")
                        } else if file_disk == Some(d.number) {
                            Some("Backup file is here")
                        } else {
                            None
                        };
                        // The disk itself: a target only when restoring a disk.
                        // (note, can be picked, amber). A disk too small as
                        // it was can still be picked: its partition sizes
                        // are set below, and the note says why fitting failed.
                        let (note, usable, warn): (String, bool, bool) = match &src_disk {
                            Some(src) => {
                                let sector = if d.sector == 0 { src.sector_size } else { d.sector };
                                match disk_why {
                                    Some(why) => (why.to_string(), false, true),
                                    None if btu_core::disk::unfit(src, d.size, sector).is_none() => {
                                        ("Erase and restore the disk here".into(), true, false)
                                    }
                                    None => match btu_core::disk::fit_layout(ver, src, d.size, sector) {
                                        Ok(_) => ("Erase and restore, partitions resized to fit".into(), true, false),
                                        Err(e) => (format!("Too small to fit: {e}"), true, true),
                                    },
                                }
                            }
                            None => (String::new(), true, false),
                        };
                        let picked = target_row_as(
                            ui,
                            w.sel == Some(Sel::Disk(d.number)),
                            icon::DRIVE,
                            &format!("Disk {}", d.number),
                            &meta,
                            &note,
                            usable,
                            warn,
                        );
                        if picked && src_disk.is_some() {
                            w.choose(Sel::Disk(d.number));
                        }
                        // Its partitions, and its free space.
                        ui.indent(("disk_parts", d.number), |ui| {
                            for p in parts.iter().filter(|p| p.disk_number == Some(d.number)) {
                                let right = if src_disk.is_some() {
                                    Ok("")
                                } else if d.offline {
                                    Err("Offline")
                                } else if d.readonly {
                                    Err("Read-only")
                                } else if p.is_system {
                                    Err("Windows")
                                } else if d.system && p.role != Role::Data {
                                    Err("Windows boot")
                                } else if file_root.as_ref().is_some_and(|r| p.root.eq_ignore_ascii_case(r)) {
                                    Err("Backup file is here")
                                } else if p.size < src_part.total_bytes
                                    && (!btu_core::disk::can_resize(src_part)
                                        || p.size < btu_core::disk::min_part_size(src_part))
                                {
                                    Err("Too small")
                                } else if p.size < src_part.total_bytes {
                                    Ok("Erase and restore here, shrunk to fit")
                                } else if p.size > src_part.total_bytes + MIB && btu_core::disk::can_resize(src_part) {
                                    Ok("Erase and restore here, grown to fit")
                                } else {
                                    Ok("Erase and restore here")
                                };
                                let picked = target_row(
                                    ui,
                                    w.sel.as_ref() == Some(&Sel::Over(p.root.clone())),
                                    icon::DISC,
                                    &p.name(),
                                    &part_meta(p),
                                    right,
                                );
                                if picked && src_disk.is_none() {
                                    w.choose(Sel::Over(p.root.clone()));
                                }
                            }
                            if d.free >= MIB {
                                let range = btu_jobs::newpart::size_range(src_part, d.free);
                                let right = if src_disk.is_some() {
                                    Ok("")
                                } else if d.offline {
                                    Err("Offline")
                                } else if d.readonly {
                                    Err("Read-only")
                                } else if range.is_none() {
                                    Err("Too small")
                                } else {
                                    Ok("New partition here")
                                };
                                let picked = target_row(
                                    ui,
                                    w.sel == Some(Sel::New(d.number)),
                                    icon::ADD,
                                    "Unallocated",
                                    &human_bytes(d.free),
                                    right,
                                );
                                if picked && src_disk.is_none() {
                                    w.choose(Sel::New(d.number));
                                    if let Some((min, max)) = range {
                                        w.size_gib = gib(src_part.total_bytes).clamp(gib(min), gib(max));
                                    }
                                }
                            }
                        });
                        ui.add_space(6.0);
                    }
                    if disks.is_empty() {
                        ui.label(RichText::new("No disks found. Load a storage driver on the Drives page.").color(MUTED()));
                    }
                }
            }
            if target_row(ui, w.sel == Some(Sel::Image), icon::FILE, "Image file", ".img", Ok("Write to a file")) {
                w.choose(Sel::Image);
            }
        });
    (start, new_part)
}

/// Where each partition of a disk restore goes: a bar the width of the
/// target disk, then a row per partition with its new size, and buttons
/// to fit the disk or keep the original layout. Returns why the layout
/// can't be used, if it can't.
fn layout_editor(
    ui: &mut egui::Ui,
    w: &mut Whole,
    ver: &Version,
    src: &btu_core::archive::DiskInfo,
    d: &DiskSpace,
) -> Option<String> {
    use btu_core::disk::{can_resize, fit_layout, layout_unfit, min_part_size, original_layout, pack, unfit};
    let sector = if d.sector == 0 { src.sector_size } else { d.sector };
    let key = Some((src.id.clone(), d.number));
    let original = original_layout(ver, &src.id);
    let fits_as_is = unfit(src, d.size, sector).is_none();
    let fitted = fit_layout(ver, src, d.size, sector);
    if w.layout_for != key {
        w.layout_for = key;
        w.layout = if fits_as_is { original.clone() } else { fitted.clone().unwrap_or_else(|_| original.clone()) };
    }

    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Partitions").family(style::semibold()));
        if ui
            .add_enabled(fits_as_is, egui::Button::new("Original layout"))
            .on_disabled_hover_text("The partitions as they were don't fit this disk")
            .clicked()
        {
            w.layout = original.clone();
            w.armed = false;
        }
        let fit_hover = match &fitted {
            Ok(_) => "Shrink or grow the NTFS partitions so the disk is filled".to_string(),
            Err(e) => format!("Can't: {e}"),
        };
        if ui.add_enabled(fitted.is_ok(), egui::Button::new("Fit to disk")).on_hover_text(fit_hover).clicked()
            && let Ok(l) = &fitted
        {
            w.layout = l.clone();
            w.armed = false;
        }
    });
    if !fits_as_is && let Err(e) = &fitted {
        ui.colored_label(AMBER(), style::label(icon::WARNING, &format!("Fit to disk can't be used: {e}")));
    }
    ui.add_space(4.0);

    // The target disk, partitions drawn to scale.
    let width = ui.available_width().min(720.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 26.0), Sense::hover());
    let paint = ui.painter_at(rect);
    paint.rect_filled(rect, 3.0, style::SURFACE());
    let scale = rect.width() / d.size.max(1) as f32;
    for pl in &w.layout {
        let p = &ver.parts[pl.part];
        let x0 = rect.left() + pl.offset as f32 * scale;
        let x1 = (rect.left() + (pl.offset + pl.size) as f32 * scale).max(x0 + 3.0).min(rect.right());
        let r = egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom()));
        let fill = if can_resize(p) { ACCENT_BG() } else { style::SURFACE2() };
        paint.rect_filled(r.shrink2(egui::vec2(0.5, 0.0)), 2.0, fill);
        if r.width() > 60.0 {
            paint.text(
                r.center(),
                Align2::CENTER_CENTER,
                format!("{} {}", p.name(), human_bytes(pl.size)),
                FontId::proportional(11.0),
                style::TEXT(),
            );
        }
    }
    ui.add_space(4.0);

    // A row each: name, filesystem, new size (resizable ones), the range.
    let mut sizes: Vec<u64> = w.layout.iter().map(|p| p.size).collect();
    let mut changed = false;
    egui::Grid::new("disk_layout").num_columns(4).spacing([14.0, 4.0]).show(ui, |ui| {
        for (k, pl) in w.layout.iter().enumerate() {
            let p = &ver.parts[pl.part];
            ui.label(RichText::new(p.name()).family(style::semibold()));
            let fs = if p.partition.filesystem.is_empty() { "no filesystem" } else { &p.partition.filesystem };
            ui.label(RichText::new(format!("{fs} · was {}", human_bytes(p.total_bytes))).color(MUTED()));
            if can_resize(p) {
                let min = min_part_size(p).div_ceil(MIB) * MIB;
                let mut g = gib(pl.size);
                let r = ui.add(egui::DragValue::new(&mut g).range(gib(min)..=gib(d.size)).speed(0.5).fixed_decimals(2).suffix(" GiB"));
                if r.changed() {
                    sizes[k] = if g == gib(p.total_bytes) { p.total_bytes } else { ((g * GIB) as u64 / MIB * MIB).max(min) };
                    changed = true;
                }
                ui.label(RichText::new(format!("at least {}", human_bytes(min))).size(11.5).color(MUTED()));
            } else {
                ui.label(human_bytes(pl.size));
                ui.label(RichText::new("kept at its size").size(11.5).color(MUTED()));
            }
            ui.end_row();
        }
    });
    if changed {
        w.layout = pack(ver, &src.id, &sizes);
        w.armed = false;
    }
    let end = w.layout.iter().map(|p| p.offset + p.size).max().unwrap_or(0);
    let why = layout_unfit(ver, src, &w.layout, d.size, sector);
    ui.add_space(2.0);
    match &why {
        Some(e) => {
            ui.colored_label(AMBER(), style::label(icon::WARNING, e));
        }
        None => {
            ui.label(
                RichText::new(format!("{} left unallocated at the end", human_bytes(d.size.saturating_sub(end))))
                    .size(11.5)
                    .color(MUTED()),
            );
        }
    }
    why
}

/// A whole-partition or whole-disk restore to start.
pub enum WholeJob {
    New { disk: u32, size: u64 },
    Replace { root: String },
    Image { file: PathBuf },
    Disk { disk: String, target: u32, layout: Layout },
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
    let verify = super::prefs::verify_restore(app);
    let checked = if verify { ", verified" } else { "" };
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
            WholeJob::New { disk, size } => {
                btu_jobs::newpart::restore_to_new_partition(&path, id, part, disk, size, verify, &mut say)
                    .map(|at| format!("Restored backup #{id} to {at}{checked}"))
            }
            WholeJob::Replace { root } => btu_jobs::newpart::restore_over_partition(&path, id, part, &root, verify, &mut say)
                .map(|at| format!("Restored backup #{id} over {at}{checked}")),
            WholeJob::Disk { disk, target, layout } => {
                btu_jobs::newpart::restore_whole_disk(&path, id, &disk, target, &layout, verify, &mut say)
                    .map(|at| format!("Restored backup #{id} to {at}{checked}"))
            }
            WholeJob::DiskImage { disk, file } => {
                btu_jobs::newpart::restore_disk_to_image(&path, id, &disk, &file, verify, &mut say)
                    .map(|at| format!("Restored backup #{id} to {at}{checked}"))
            }
            WholeJob::Image { file } => (|| {
                let a = Archive::open(&path).map_err(|e| e.to_string())?;
                let mut src = a.part_reader(id, part).map_err(|e| e.to_string())?;
                btu_core::partition::write_blocks_to_file(&mut src, &file, verify, &mut |s| {
                    if s.verify_total > 0 {
                        return say(&btu_jobs::newpart::image_verify_line(s));
                    }
                    say(&format!("{} of {} written", human_bytes(s.bytes_written), human_bytes(s.to_write)))
                })
                .map_err(|e| e.to_string())?;
                Ok(format!("Wrote backup #{id} to {}{checked}", file.display()))
            })(),
        };
        Done::Message(r)
    });
}

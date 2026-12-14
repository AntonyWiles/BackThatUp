//! Browse snapshots in a repository, restore files or folders, verify and
//! test-restore.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use btu_core::snapshot::Kind as EntryKind;
use btu_core::{Repo, Snapshot, partition, restore, testrestore, time, verify};
use btu_jobs::Kind;
use btu_scan::human_bytes;
use egui::{self, Align2, Color32, FontId, RichText, Sense};

use super::style::{self, ACCENT, ACCENT_BG, AMBER, MUTED, icon};
use super::{App, Done, PickTarget, archive_view, editor, job_health, now_secs, picker};

#[derive(Default)]
pub struct View {
    pub repo: String,
    pub target: String,
    pub loaded_repo: Option<PathBuf>,
    pub snaps: Vec<(String, Snapshot)>,
    pub selected: Option<usize>,
    /// Folder being browsed inside the selected snapshot ("" = top).
    pub cwd: String,
    /// Parent folder -> indexes of its entries, for the selected snapshot.
    pub children: HashMap<String, Vec<usize>>,
    /// Entry chosen for a partial restore ("" = everything).
    pub pick: String,
    /// A plain-folder job whose versions are shown instead of snapshots,
    /// and those versions (newest first).
    pub folder_job: Option<String>,
    pub versions: Vec<btu_jobs::folders::Version>,
    /// A partition backup file shown instead of snapshots.
    pub archive: Option<archive_view::ArchiveView>,
    /// The first job's backup was opened on the first visit.
    opened: bool,
}

impl View {
    pub fn set_snapshots(&mut self, repo: PathBuf, mut snaps: Vec<(String, Snapshot)>) {
        snaps.reverse(); // newest first
        self.loaded_repo = Some(repo);
        self.folder_job = None;
        self.archive = None;
        self.snaps = snaps;
        self.select(if self.snaps.is_empty() { None } else { Some(0) });
    }

    pub fn select(&mut self, i: Option<usize>) {
        self.selected = i;
        self.cwd.clear();
        self.pick.clear();
        self.children.clear();
        if let Some(i) = i {
            for (idx, e) in self.snaps[i].1.entries.iter().enumerate() {
                let parent = e.path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                self.children
                    .entry(parent.to_string())
                    .or_default()
                    .push(idx);
            }
        }
    }

    /// Show a plain-folder job's versions: its own, and untagged ones
    /// holding one of its sources.
    fn show_folders(&mut self, job: &btu_jobs::Job) {
        let mut v = btu_jobs::folders::restorable(
            &job.dest_path(),
            &job.name,
            &job.sources,
        );
        v.reverse();
        self.versions = v;
        self.folder_job = Some(job.name.clone());
        self.archive = None;
    }

    /// Show the partition backup file `path`.
    pub fn show_archive(&mut self, path: &std::path::Path) -> Result<(), String> {
        self.archive = Some(archive_view::ArchiveView::open(path)?);
        self.folder_job = None;
        self.loaded_repo = None;
        Ok(())
    }
}

pub(super) fn explore(path: impl AsRef<std::ffi::OsStr>) {
    if std::env::var_os("BTU_NO_SHELL").is_none() {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
}

const ROW_H: f32 = 22.0;

/// What Open does with a typed path: a `.btu` file opens as a partition
/// backup, anything else as a backup folder.
fn open_target(path: &str) -> (Option<String>, Option<PathBuf>) {
    let r = path.trim().to_string();
    if archive_view::is_backup_file(&r) { (None, Some(PathBuf::from(r))) } else { (Some(r), None) }
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let busy = app.busy();
    let now = now_secs();
    style::page_header(ui, icon::HISTORY, "Restore", |_| {});

    // First visit: open the first job's backup, so there is something to see.
    if !app.restore.opened && !busy {
        app.restore.opened = true;
        if app.restore.loaded_repo.is_none()
            && app.restore.folder_job.is_none()
            && app.restore.archive.is_none()
            && let Some(j) = app.cfg.jobs.iter().find(|j| {
                j.kind.uses_repo() || j.kind == Kind::Folders || j.kind == Kind::Partition
            })
        {
            if j.kind == Kind::Partition {
                let f = j.backup_file();
                if f.is_file() || j.split_files {
                    let _ = app.restore.show_archive(&f);
                }
            } else if j.kind == Kind::Folders {
                let j = j.clone();
                app.restore.show_folders(&j);
            } else if j.dest_path().join("config").is_file() {
                app.restore.repo = j.destination.clone();
                load(app, ctx);
            }
        }
    }

    // Left: every job's backup, then any other destination.
    let mut load_repo: Option<String> = None;
    let mut folders: Option<btu_jobs::Job> = None;
    let mut open_file: Option<PathBuf> = None;
    if app.cfg.jobs.is_empty() {
        // No jobs (always so in recovery): no job column, just a full-width
        // bar on top with the browser opening under it.
        egui::Panel::top("restore_other_top")
            .frame(egui::Frame::new().inner_margin(egui::Margin { bottom: 8, ..Default::default() }))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Backup");
                    let w = (ui.available_width() - 190.0).max(160.0);
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut app.restore.repo)
                            .desired_width(w),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    picker::button(&mut app.picker, ui, PickTarget::RestoreRepo, &app.restore.repo);
                    let open = ui
                        .add_enabled(
                            !busy && !app.restore.repo.trim().is_empty(),
                            egui::Button::new(style::label(icon::OPEN_FOLDER, "Open")),
                        )
                        .clicked();
                    if (open || enter) && !app.restore.repo.trim().is_empty() {
                        (load_repo, open_file) = open_target(&app.restore.repo);
                    }
                });
                if let Some(p) = picker::inline(&mut app.picker, ui, PickTarget::RestoreRepo) {
                    if archive_view::is_backup_file(&p) {
                        (load_repo, open_file) = open_target(&p);
                    }
                    app.restore.repo = p;
                }
            });
    } else {
    egui::Panel::left("restore_jobs")
        .default_size(300.0)
        .min_size(240.0)
        .resizable(true)
        .show(ui, |ui| {
            egui::Panel::bottom("restore_other")
                .frame(egui::Frame::new().inner_margin(egui::Margin { top: 8, ..Default::default() }))
                .show(ui, |ui| {
                    style::caption(ui, "Other destination");
                    ui.add(
                        egui::TextEdit::singleline(&mut app.restore.repo)
                            .desired_width(ui.available_width()),
                    );
                    ui.horizontal(|ui| {
                        picker::button(&mut app.picker, ui, PickTarget::RestoreRepo, &app.restore.repo);
                        if ui
                            .add_enabled(
                                !busy && !app.restore.repo.trim().is_empty(),
                                egui::Button::new(style::label(icon::OPEN_FOLDER, "Open")),
                            )
                            .clicked()
                        {
                            (load_repo, open_file) = open_target(&app.restore.repo);
                        }
                    });
                    if let Some(p) = picker::inline(&mut app.picker, ui, PickTarget::RestoreRepo) {
                        if archive_view::is_backup_file(&p) {
                            (load_repo, open_file) = open_target(&p);
                        }
                        app.restore.repo = p;
                    }
                });
            ui.add_space(2.0);
            egui::ScrollArea::vertical()
                .id_salt("restore_jobs_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let v = &app.restore;
                    for j in &app.cfg.jobs {
                        let (color, health) = job_health(j, &app.state, now);
                        let (ic, kind) = editor::kind_word(j.kind);
                        let selected = if j.kind == Kind::Folders {
                            v.folder_job.as_deref() == Some(j.name.as_str())
                        } else if j.kind == Kind::Partition {
                            v.archive.as_ref().is_some_and(|a| {
                                same_path(&a.path, &j.backup_file().to_string_lossy())
                            })
                        } else {
                            v.folder_job.is_none()
                                && v.loaded_repo
                                    .as_ref()
                                    .is_some_and(|r| same_path(r, &j.dest_path().to_string_lossy()))
                        };
                        let r = style::select_card(ui, selected, |ui| {
                            ui.horizontal(|ui| {
                                style::dot(ui, color, 4.5);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&j.name).family(style::semibold()).size(13.5),
                                    )
                                    .truncate(),
                                );
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(style::label(ic, kind)).size(11.5).color(MUTED()),
                                )
                                .truncate(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(style::label(icon::FORWARD, &j.destination))
                                        .size(11.5)
                                        .color(MUTED()),
                                )
                                .truncate(),
                            );
                        })
                        .on_hover_text(format!("{}\n{health}", j.destination));
                        if r.clicked() {
                            if j.kind == Kind::Folders {
                                folders = Some(j.clone());
                            } else if j.kind == Kind::Partition {
                                open_file = Some(j.backup_file());
                            } else if j.kind.uses_repo() {
                                load_repo = Some(j.destination.clone());
                            } else {
                                explore(j.dest_path());
                            }
                        }
                    }
                });
        });
    }
    if let Some(r) = load_repo
        && !busy
    {
        app.restore.repo = r;
        load(app, ctx);
    }
    if let Some(j) = folders {
        app.restore.show_folders(&j);
    }
    if let Some(f) = open_file
        && !busy
        && let Err(e) = app.restore.show_archive(&f)
    {
        app.toast(e, false);
    }
    if app.restore.archive.is_some() {
        archive_view::show(app, ui, ctx);
        return;
    }

    if let Some(job) = app.restore.folder_job.clone() {
        folder_versions(app, ui, &job);
        return;
    }
    let Some(repo_path) = app.restore.loaded_repo.clone() else {
        return;
    };

    // Middle: the snapshots in the destination.
    let mut select = None;
    let mut check = None;
    egui::Panel::left("snapshots")
        .default_size(340.0)
        .min_size(260.0)
        .resizable(true)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                style::title(ui, icon::LIBRARY, "Snapshots");
                style::badge(ui, &app.restore.snaps.len().to_string(), MUTED(), style::SURFACE2());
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
                    RichText::new(repo_path.to_string_lossy()).size(11.5).color(MUTED()),
                )
                .truncate(),
            );
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("snapshots_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (i, (id, s)) in app.restore.snaps.iter().enumerate() {
                        let r = style::select_card(ui, app.restore.selected == Some(i), |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(time::date(s.time))
                                        .family(style::semibold())
                                        .size(13.0),
                                );
                                ui.label(
                                    RichText::new(time::ago(s.time, now)).size(11.5).color(MUTED()),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(id.get(..8).unwrap_or(id))
                                                .monospace()
                                                .size(11.0)
                                                .color(MUTED()),
                                        );
                                    },
                                );
                            });
                            let detail = match &s.image {
                                Some(img) => format!(
                                    "{} blocks · {}",
                                    img.block_count(),
                                    human_bytes(img.total_bytes)
                                ),
                                None => format!("{} files · {}", s.files, human_bytes(s.bytes)),
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{detail} · {}", s.source))
                                        .size(11.5)
                                        .color(MUTED()),
                                )
                                .truncate(),
                            );
                            let tags: Vec<(&str, Color32)> = [
                                (s.is_image(), "Partition image", ACCENT()),
                                (!s.is_image() && s.is_partition(), "Partition", ACCENT()),
                                (s.vss, "Shadow copy", MUTED()),
                            ]
                            .into_iter()
                            .filter(|t| t.0)
                            .map(|t| (t.1, t.2))
                            .collect();
                            if !tags.is_empty() || !s.errors.is_empty() {
                                ui.horizontal(|ui| {
                                    for (t, c) in tags {
                                        style::badge(ui, t, c, style::SURFACE2());
                                    }
                                    if !s.errors.is_empty() {
                                        style::badge(
                                            ui,
                                            &format!("{} unreadable", s.errors.len()),
                                            AMBER(),
                                            style::SURFACE2(),
                                        );
                                    }
                                });
                            }
                        });
                        if r.clicked() {
                            select = Some(i);
                        }
                    }
                    if app.restore.snaps.is_empty() {
                        ui.label(RichText::new("No snapshots").color(MUTED()));
                    }
                });
        });
    if let Some(i) = select {
        app.restore.select(Some(i));
    }
    if let Some(full) = check {
        verify_repo(app, ctx, repo_path.clone(), full);
    }

    let Some(sel) = app.restore.selected else {
        return;
    };
    let is_image = app.restore.snaps[sel].1.is_image();

    // Bottom of the browser: where to restore to, and the buttons.
    let mut do_restore = false;
    let mut do_test = false;
    let verify_was = super::prefs::verify_restore(app);
    let mut verify = verify_was;
    egui::Panel::bottom("restore_bar")
        .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 8)))
        .show(ui, |ui| {
            let v = &mut app.restore;
            ui.horizontal(|ui| {
                ui.label(if is_image { "Restore image to" } else { "Restore to" });
                ui.add(
                    egui::TextEdit::singleline(&mut v.target)
                        .desired_width(420.0),
                );
                picker::button(&mut app.picker, ui, PickTarget::RestoreTarget, &v.target);
                ui.add_space(12.0);
                let what = if is_image {
                    "image".to_string()
                } else if v.pick.is_empty() {
                    "everything".to_string()
                } else {
                    format!("'{}'", v.pick.rsplit('/').next().unwrap_or(&v.pick))
                };
                ui.checkbox(&mut verify, "Verify");
                if style::primary(
                    ui,
                    !busy && !v.target.trim().is_empty(),
                    icon::HISTORY,
                    &format!("Restore {what}"),
                )
                .clicked()
                {
                    do_restore = true;
                }
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(style::label(
                            icon::CHECK,
                            if is_image { "Verify sample blocks" } else { "Test restore" },
                        )),
                    )
                    .clicked()
                {
                    do_test = true;
                }
                if !is_image && !v.pick.is_empty() {
                    ui.add_space(8.0);
                    if style::chip(ui, &v.pick, true, ACCENT(), true, false).removed {
                        v.pick.clear();
                    }
                }
            });
            if let Some(p) = picker::inline(&mut app.picker, ui, PickTarget::RestoreTarget) {
                app.restore.target = p;
            }
        });
    super::prefs::keep_verify_restore(app, verify_was, verify);

    let v = &mut app.restore;
    let snap = &v.snaps[sel].1;
    if let Some(img) = &snap.image {
        image_card(ui, snap, img);
    } else {
        browser(v, sel, ui);
    }

    if do_restore && let Err(e) = start_restore(app, ctx) {
        app.toast(e, false);
    }
    if do_test && let Err(e) = start_test(app, ctx) {
        app.toast(e, false);
    }
}

fn same_path(a: &std::path::Path, b: &str) -> bool {
    let a = a.to_string_lossy();
    a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim().trim_end_matches('\\'))
}

/// A plain-folder job's versions: each is a normal folder to open and copy
/// from.
fn folder_versions(app: &mut App, ui: &mut egui::Ui, job: &str) {
    let now = now_secs();
    let found = app.cfg.jobs.iter().find(|j| j.name == job).cloned();
    let dest = found.as_ref().map(|j| j.dest_path().display().to_string()).unwrap_or_default();
    ui.horizontal(|ui| {
        style::title(ui, icon::FOLDER, job);
        style::badge(
            ui,
            &format!("{} versions", app.restore.versions.len()),
            MUTED(),
            style::SURFACE2(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if style::button(ui, icon::OPEN_FOLDER, "Open destination").clicked() {
                explore(&dest);
            }
            if style::icon_button(ui, icon::REFRESH, "Refresh").clicked()
                && let Some(j) = &found
            {
                app.restore.show_folders(j);
            }
        });
    });
    ui.add(egui::Label::new(RichText::new(&dest).size(11.5).color(MUTED())).truncate());
    ui.add_space(6.0);
    let w = ui.available_width();
    let (when_w, ago_w, open_w) = (190.0, 160.0, 90.0);
    let name_w = (w - when_w - ago_w - open_w - 20.0).max(160.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        style::column_head(ui, name_w, "Version", false);
        style::column_head(ui, when_w, "Started", false);
        style::column_head(ui, ago_w, "", false);
    });
    ui.separator();
    let mut open = None;
    egui::ScrollArea::vertical()
        .id_salt("restore_versions")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (i, v) in app.restore.versions.iter().enumerate() {
                let (r, resp) = ui.allocate_exact_size(egui::vec2(w, ROW_H), Sense::click());
                let p = ui.painter();
                if resp.hovered() {
                    p.rect_filled(r, 4, style::HOVER());
                } else if i % 2 == 1 {
                    p.rect_filled(r, 0, style::SURFACE());
                }
                let y = r.center().y;
                let x = r.left() + 6.0;
                p.text(egui::pos2(x, y), Align2::LEFT_CENTER, icon::FOLDER, FontId::proportional(13.0), AMBER());
                p.text(egui::pos2(x + 22.0, y), Align2::LEFT_CENTER, &v.name, FontId::proportional(13.0), style::TEXT());
                p.text(egui::pos2(r.left() + name_w + 6.0, y), Align2::LEFT_CENTER, time::date(v.time), FontId::proportional(13.0), MUTED());
                p.text(egui::pos2(r.left() + name_w + when_w + 6.0, y), Align2::LEFT_CENTER, time::ago(v.time, now), FontId::proportional(12.0), MUTED());
                let b = egui::Rect::from_min_size(
                    egui::pos2(r.left() + name_w + when_w + ago_w, r.top() + 1.0),
                    egui::vec2(open_w - 10.0, ROW_H - 2.0),
                );
                if ui
                    .put(b, egui::Button::new(style::label(icon::OPEN_FOLDER, "Open")).small())
                    .clicked()
                    || resp.double_clicked()
                {
                    open = Some(v.path.clone());
                }
            }
            if app.restore.versions.is_empty() {
                ui.label(RichText::new("No versions").color(MUTED()));
            }
        });
    if let Some(p) = open {
        explore(p);
    }
}

/// A raw partition image: what is in it.
fn image_card(ui: &mut egui::Ui, snap: &Snapshot, img: &btu_core::snapshot::PartitionImage) {
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::DISC, &format!("Partition image of {}", snap.source));
        if let Some(pi) = &snap.partition {
            let mut meta = Vec::new();
            if !pi.label.is_empty() {
                meta.push(pi.label.clone());
            }
            if !pi.filesystem.is_empty() {
                meta.push(pi.filesystem.clone());
            }
            if let Some(d) = pi.disk_number {
                meta.push(match pi.partition_number {
                    Some(n) => format!("Disk {d}, partition {n}"),
                    None => format!("Disk {d}"),
                });
            }
            if !pi.style.is_empty() && pi.style != "unknown" {
                meta.push(pi.style.to_uppercase());
            }
            if pi.is_system {
                meta.push("System partition".into());
            }
            if !meta.is_empty() {
                ui.label(RichText::new(meta.join("  ·  ")).color(ACCENT()));
            }
        }
        ui.add_space(6.0);
        egui::Grid::new("image_facts").num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
            for (k, val) in [
                ("Partition size", human_bytes(img.total_bytes)),
                ("Block size", human_bytes(u64::from(img.block_size))),
                ("Stored blocks", img.block_count().to_string()),
                ("Unallocated, skipped", human_bytes(img.unallocated_bytes)),
                (
                    "Excluded, zeroed",
                    format!("{} ({} files)", human_bytes(img.excluded_bytes), img.excluded_files),
                ),
                ("Zero blocks, skipped", human_bytes(img.zero_bytes)),
                ("Image file", img.container.clone()),
                ("Image file size", human_bytes(img.stored_bytes)),
            ] {
                if val.is_empty() || (k == "Image file size" && img.container.is_empty()) {
                    continue;
                }
                ui.label(RichText::new(k).color(MUTED()));
                ui.label(val);
                ui.end_row();
            }
        });
    });
}

/// The selected snapshot's folders and files, one folder at a time.
fn browser(v: &mut View, sel: usize, ui: &mut egui::Ui) {
    let snap = &v.snaps[sel].1;
    if let Some(pi) = &snap.partition {
        let mut meta = vec![pi.mount.clone()];
        if !pi.label.is_empty() {
            meta.push(pi.label.clone());
        }
        if !pi.filesystem.is_empty() {
            meta.push(pi.filesystem.clone());
        }
        if let Some(d) = pi.disk_number {
            meta.push(match pi.partition_number {
                Some(n) => format!("Disk {d}, partition {n}"),
                None => format!("Disk {d}"),
            });
        }
        ui.label(RichText::new(style::label(icon::DISC, &meta.join(" · "))).size(11.5).color(MUTED()));
    }

    // Breadcrumb, with a button to go up.
    let mut go: Option<String> = None;
    ui.horizontal(|ui| {
        let up = ui
            .add_enabled(!v.cwd.is_empty(), egui::Button::new(icon::UP))
            .on_hover_text("Up (Backspace)");
        if up.clicked() || (!v.cwd.is_empty() && ui.input(|i| i.key_pressed(egui::Key::Backspace)) && !ui.ctx().egui_wants_keyboard_input()) {
            go = Some(v.cwd.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default());
        }
        ui.spacing_mut().item_spacing.x = 2.0;
        if ui.add(egui::Button::new(RichText::new(&snap.source).strong()).frame_when_inactive(false)).clicked() {
            go = Some(String::new());
        }
        let mut acc = String::new();
        for part in v.cwd.split('/').filter(|p| !p.is_empty()) {
            ui.label(RichText::new("›").color(MUTED()));
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            if ui.add(egui::Button::new(part).frame_when_inactive(false)).clicked() {
                go = Some(acc.clone());
            }
        }
    });
    ui.add_space(4.0);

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

    let mut items: Vec<usize> = v.children.get(&v.cwd).cloned().unwrap_or_default();
    items.sort_by(|&a, &b| {
        let (ea, eb) = (&snap.entries[a], &snap.entries[b]);
        (eb.kind == EntryKind::Dir)
            .cmp(&(ea.kind == EntryKind::Dir))
            .then_with(|| ea.path.to_lowercase().cmp(&eb.path.to_lowercase()))
    });
    let mut pick = None;
    if items.is_empty() {
        ui.label(RichText::new("Empty").color(MUTED()));
    }
    ui.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::vertical()
        .id_salt(("restore_browse", sel, v.cwd.clone()))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, items.len(), |ui, range| {
            for (n, &idx) in items[range.clone()].iter().enumerate() {
                let e = &snap.entries[idx];
                let name = e.path.rsplit('/').next().unwrap_or(&e.path);
                let dir = e.kind == EntryKind::Dir;
                let (r, resp) = ui.allocate_exact_size(egui::vec2(w, ROW_H), Sense::click());
                let p = ui.painter();
                if v.pick == e.path {
                    p.rect_filled(r, 4, ACCENT_BG());
                } else if resp.hovered() {
                    p.rect_filled(r, 4, style::HOVER());
                } else if (range.start + n) % 2 == 1 {
                    p.rect_filled(r, 0, style::SURFACE());
                }
                let y = r.center().y;
                let x = r.left() + 6.0;
                let (ic, c) = if dir { (icon::FOLDER, AMBER()) } else { (icon::FILE, MUTED()) };
                p.text(egui::pos2(x, y), Align2::LEFT_CENTER, ic, FontId::proportional(13.0), c);
                let name_r = egui::Rect::from_x_y_ranges((x + 22.0)..=(r.left() + name_w - 6.0), r.y_range());
                p.with_clip_rect(name_r).text(
                    name_r.left_center(),
                    Align2::LEFT_CENTER,
                    name,
                    FontId::proportional(13.0),
                    style::TEXT(),
                );
                if !dir {
                    p.text(
                        egui::pos2(r.left() + name_w + size_w - 6.0, y),
                        Align2::RIGHT_CENTER,
                        human_bytes(e.size),
                        FontId::proportional(12.5),
                        MUTED(),
                    );
                    p.text(
                        egui::pos2(r.left() + name_w + size_w + 6.0, y),
                        Align2::LEFT_CENTER,
                        time::date((e.mtime_ns.max(0) / 1_000_000_000) as u64),
                        FontId::proportional(12.5),
                        MUTED(),
                    );
                }
                if resp.clicked() {
                    pick = Some(e.path.clone());
                }
                if resp.double_clicked() && dir {
                    go = Some(e.path.clone());
                }
                resp.context_menu(|ui| {
                    if ui.button("Select for restore").clicked() {
                        pick = Some(e.path.clone());
                        ui.close();
                    }
                    if dir && ui.button("Open").clicked() {
                        go = Some(e.path.clone());
                        ui.close();
                    }
                    if ui.button("Copy path").clicked() {
                        ui.ctx().copy_text(e.path.clone());
                        ui.close();
                    }
                });
            }
        });
    if let Some(p) = pick {
        v.pick = p;
    }
    if let Some(g) = go {
        v.cwd = g.clone();
        v.pick = g;
    }
}

/// Restore the chosen item (or everything) of the selected snapshot into
/// the target folder, in the background.
pub fn start_restore(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    let verify = super::prefs::verify_restore(app);
    let checked = if verify { ", verified" } else { "" };
    let v = &app.restore;
    let (Some(repo), Some(sel)) = (v.loaded_repo.clone(), v.selected) else {
        return Err("open a backup destination and select a snapshot first".into());
    };
    if v.target.trim().is_empty() {
        return Err("choose a folder to restore to".into());
    }
    if btu_jobs::vdisk::is_virtual(v.target.trim()) {
        return Err("files can't be restored into a virtual disk; choose a folder outside it".into());
    }
    let (snap_id, snap) = v.snaps[sel].clone();
    let target = PathBuf::from(v.target.trim());
    let pick = v.pick.clone();
    let what = if snap.is_image() {
        "partition image".to_string()
    } else if pick.is_empty() {
        "everything".to_string()
    } else {
        format!("'{pick}'")
    };
    app.spawn(ctx, format!("Restoring {what}"), None, move |set, _| {
        let r = (|| {
            let repo = Repo::open(&repo).map_err(|e| e.to_string())?;
            if snap.is_image() {
                let (out_path, st) = partition::restore_image_to_file(&repo, &snap, &target, verify, &mut |s| {
                    if s.verify_total > 0 {
                        return set(btu_jobs::newpart::image_verify_line(s));
                    }
                    set(format!(
                        "{} blocks ({} written) of {}",
                        s.blocks,
                        human_bytes(s.bytes_written),
                        human_bytes(s.total_bytes)
                    ))
                })
                .map_err(|e| e.to_string())?;
                return Ok(format!(
                    "Restored partition image {} ({}, {} blocks) to {}{checked}",
                    &snap_id[..8],
                    human_bytes(st.total_bytes),
                    st.blocks,
                    out_path.display()
                ));
            }
            let only = (!pick.is_empty()).then_some(pick.as_str());
            let st = restore::restore(&repo, &snap, &target, only, verify, &mut |s, cur| {
                set(format!(
                    "{} files, {}  {cur}",
                    s.files,
                    human_bytes(s.bytes)
                ))
            })
            .map_err(|e| e.to_string())?;
            let msg = format!(
                "Restored {} files ({}) from snapshot {} to {}{}",
                st.files,
                human_bytes(st.bytes),
                &snap_id[..8],
                target.display(),
                if verify { format!(", {} verified", st.verified) } else { String::new() }
            );
            if st.errors.is_empty() {
                Ok(msg)
            } else {
                Err(format!(
                    "{msg}, but {} items failed:\n{}",
                    st.errors.len(),
                    st.errors
                        .iter()
                        .take(20)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n")
                ))
            }
        })();
        Done::Message(r)
    });
    Ok(format!("restoring {what}"))
}

/// Test-restore 50 random files of the selected snapshot, in the background.
pub fn start_test(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    let v = &app.restore;
    let (Some(repo), Some(sel)) = (v.loaded_repo.clone(), v.selected) else {
        return Err("open a backup destination and select a snapshot first".into());
    };
    let snap = v.snaps[sel].1.clone();
    app.spawn(ctx, "Test restore", None, move |set, _| {
        let r = (|| {
            let repo = Repo::open(&repo).map_err(|e| e.to_string())?;
            let t = testrestore::test_restore(&repo, &snap, Some(50), None, false, &mut |i, n, cur| {
                set(format!(
                    "{} {i} of {n}  {cur}",
                    if snap.is_image() { "block" } else { "file" }
                ))
            })
            .map_err(|e| e.to_string())?;
            let msg = if snap.is_image() {
                format!(
                    "Image block check: {} blocks ({}) verified against BLAKE3 hashes",
                    t.checked,
                    human_bytes(t.bytes)
                )
            } else {
                format!(
                    "Test restore: {} files checked, {} identical, {} changed since the backup, {} no longer on disk",
                    t.checked, t.identical, t.changed_since, t.original_gone
                )
            };
            if t.ok() {
                Ok(msg)
            } else {
                Err(format!("{msg}; {} FAILED:\n{}", t.failures.len(), t.failures.join("\n")))
            }
        })();
        Done::Message(r)
    });
    Ok("test restore started".into())
}

pub fn load(app: &mut App, ctx: &egui::Context) {
    // A destination that names its drive (`%SERIAL=…%`, `%LABEL=…%`) is
    // read from wherever that drive is now.
    let repo = match btu_jobs::volume::resolve(app.restore.repo.trim()) {
        Ok(p) => PathBuf::from(p),
        Err(e) => {
            app.toast(format!("{}: {e}", app.restore.repo.trim()), false);
            return;
        }
    };
    app.spawn(ctx, "Reading snapshots", None, move |_, _| {
        let r = Repo::open(&repo)
            .and_then(|r| r.snapshots())
            .map_err(|e| e.to_string());
        Done::Snapshots(repo, r)
    });
}

pub fn verify_repo(app: &mut App, ctx: &egui::Context, repo: PathBuf, full: bool) {
    app.spawn(ctx, if full { "Full check" } else { "Quick check" }, None, move |set, cancel| {
        let r = (|| {
            let mut repo = Repo::open(&repo).map_err(|e| e.to_string())?;
            let r = verify::verify(&mut repo, full, &mut |d, n| {
                if !cancel.load(Ordering::Relaxed) {
                    set(format!("{d} of {n}"))
                }
            })
            .map_err(|e| e.to_string())?;
            let mut msg = format!(
                "{} snapshots, {} chunks referenced, {} stored, {} unused",
                r.snapshots, r.referenced, r.stored, r.unreferenced
            );
            if r.images > 0 {
                msg.push_str(&format!(", {} image files", r.images));
            }
            if r.ok() {
                Ok(format!("Check OK: {msg}"))
            } else {
                Err(format!(
                    "Check FAILED: {} missing, {} damaged, {} unreadable snapshots ({msg})",
                    r.missing.len() + r.missing_images.len(),
                    r.damaged.len() + r.damaged_images.len(),
                    r.bad_snapshots.len()
                ))
            }
        })();
        Done::Message(r)
    });
}

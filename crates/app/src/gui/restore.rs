//! Browse snapshots in a repository, restore files or folders, verify and
//! test-restore.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use btu_core::snapshot::Kind as EntryKind;
use btu_core::{Repo, Snapshot, restore, testrestore, time, verify};
use btu_scan::human_bytes;
use egui::{self, RichText};

use super::{App, Done, PickTarget, picker};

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
}

impl View {
    pub fn set_snapshots(&mut self, repo: PathBuf, mut snaps: Vec<(String, Snapshot)>) {
        snaps.reverse(); // newest first
        self.loaded_repo = Some(repo);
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
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let busy = app.busy();
    ui.horizontal(|ui| {
        ui.label("Backup destination:");
        ui.add(egui::TextEdit::singleline(&mut app.restore.repo).desired_width(380.0));
        picker::button(&mut app.picker, ui, PickTarget::RestoreRepo, &app.restore.repo);
        if ui.add_enabled(!busy, egui::Button::new("Open")).clicked() {
            load(app, ctx);
        }
    });
    if let Some(p) = picker::inline(&mut app.picker, ui, PickTarget::RestoreRepo) {
        app.restore.repo = p;
    }
    let repos: Vec<String> = app
        .cfg
        .jobs
        .iter()
        .filter(|j| j.kind == btu_jobs::Kind::Versioned)
        .map(|j| j.destination.clone())
        .collect();
    if !repos.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.weak("From jobs:");
            for r in repos {
                if ui.small_button(&r).clicked() {
                    app.restore.repo = r;
                    load(app, ctx);
                }
            }
        });
    }
    // Plain-folder backups need no restoring: open the version and copy.
    let folder_jobs: Vec<(String, String)> = app
        .cfg
        .jobs
        .iter()
        .filter(|j| j.kind == btu_jobs::Kind::Folders)
        .map(|j| (j.name.clone(), j.destination.clone()))
        .collect();
    for (name, dest) in folder_jobs {
        let versions = btu_jobs::folders::list(std::path::Path::new(&dest));
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("{name}: {} versions in plain folders", versions.len()));
            if ui.small_button("Open destination").clicked() {
                let _ = std::process::Command::new("explorer").arg(&dest).spawn();
            }
            for v in versions.iter().rev().take(8) {
                if ui
                    .small_button(&v.name)
                    .on_hover_text("Open this version in Explorer; copy back what you need")
                    .clicked()
                {
                    let _ = std::process::Command::new("explorer").arg(&v.path).spawn();
                }
            }
        });
    }
    let Some(repo_path) = app.restore.loaded_repo.clone() else {
        ui.add_space(20.0);
        ui.weak("Open a backup destination to see its snapshots.");
        return;
    };
    ui.horizontal(|ui| {
        ui.strong(format!(
            "{}  ({} snapshots)",
            repo_path.display(),
            app.restore.snaps.len()
        ));
        ui.separator();
        if ui
            .add_enabled(!busy, egui::Button::new("Quick check"))
            .clicked()
        {
            verify_repo(app, ctx, repo_path.clone(), false);
        }
        if ui
            .add_enabled(!busy, egui::Button::new("Full check"))
            .on_hover_text("Re-read and re-hash every chunk")
            .clicked()
        {
            verify_repo(app, ctx, repo_path.clone(), true);
        }
    });
    ui.separator();

    let mut select = None;
    egui::Panel::left("snapshots")
        .default_size(330.0)
        .show(ui, |ui| {
            ui.heading("Snapshots");
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (i, (id, s)) in app.restore.snaps.iter().enumerate() {
                    let text = format!(
                        "{}  {}{}\n{}  |  {} files, {}{}",
                        time::format(s.time),
                        &id[..8],
                        if s.vss { "  (shadow copy)" } else { "" },
                        s.source,
                        s.files,
                        human_bytes(s.bytes),
                        if s.errors.is_empty() {
                            String::new()
                        } else {
                            format!(", {} unreadable", s.errors.len())
                        }
                    );
                    if ui
                        .selectable_label(app.restore.selected == Some(i), text)
                        .clicked()
                    {
                        select = Some(i);
                    }
                }
            });
        });
    if let Some(i) = select {
        app.restore.select(Some(i));
    }

    let Some(sel) = app.restore.selected else {
        return;
    };
    let v = &mut app.restore;
    let snap = &v.snaps[sel].1;

    // Breadcrumb.
    let mut go: Option<String> = None;
    ui.horizontal_wrapped(|ui| {
        if ui.link(RichText::new(&snap.source).strong()).clicked() {
            go = Some(String::new());
        }
        let mut acc = String::new();
        for part in v.cwd.split('/').filter(|p| !p.is_empty()) {
            ui.label(">");
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            if ui.link(part).clicked() {
                go = Some(acc.clone());
            }
        }
    });

    // Room under the list for "Restore to" (and its folder picker).
    let below = if app.picker.is_some() { 400.0 } else { 110.0 };
    let list_h = (ui.available_height() - below).max(120.0);
    egui::ScrollArea::vertical()
        .max_height(list_h)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut items: Vec<usize> = v.children.get(&v.cwd).cloned().unwrap_or_default();
            items.sort_by(|&a, &b| {
                let (ea, eb) = (&snap.entries[a], &snap.entries[b]);
                (eb.kind == EntryKind::Dir)
                    .cmp(&(ea.kind == EntryKind::Dir))
                    .then_with(|| ea.path.to_lowercase().cmp(&eb.path.to_lowercase()))
            });
            if items.is_empty() {
                ui.weak("(empty)");
            }
            for idx in items {
                let e = &snap.entries[idx];
                let name = e.path.rsplit('/').next().unwrap_or(&e.path);
                ui.horizontal(|ui| {
                    let label = match e.kind {
                        EntryKind::Dir => format!("{name}/"),
                        EntryKind::File => name.to_string(),
                    };
                    let r = ui.selectable_label(v.pick == e.path, label);
                    if r.clicked() {
                        v.pick = e.path.clone();
                    }
                    if r.double_clicked() && e.kind == EntryKind::Dir {
                        go = Some(e.path.clone());
                    }
                    r.context_menu(|ui| {
                        if ui.button("Select for restore").clicked() {
                            v.pick = e.path.clone();
                            ui.close();
                        }
                        if e.kind == EntryKind::Dir && ui.button("Open").clicked() {
                            go = Some(e.path.clone());
                            ui.close();
                        }
                        if ui.button("Copy path").clicked() {
                            ui.ctx().copy_text(e.path.clone());
                            ui.close();
                        }
                    });
                    if e.kind == EntryKind::File {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.weak(format!(
                                "{}   {}",
                                time::format((e.mtime_ns.max(0) / 1_000_000_000) as u64),
                                human_bytes(e.size)
                            ));
                        });
                    }
                });
            }
        });
    if let Some(g) = go {
        v.cwd = g.clone();
        v.pick = g;
    }

    ui.separator();
    ui.horizontal(|ui| {
        ui.label("Restore to:");
        ui.add(
            egui::TextEdit::singleline(&mut v.target)
                .hint_text("an empty or new folder")
                .desired_width(340.0),
        );
        picker::button(&mut app.picker, ui, PickTarget::RestoreTarget, &v.target);
    });
    if let Some(p) = picker::inline(&mut app.picker, ui, PickTarget::RestoreTarget) {
        v.target = p;
    }
    let what = if v.pick.is_empty() {
        "everything".to_string()
    } else {
        format!("'{}'", v.pick)
    };
    let target = v.target.clone();
    let pick = v.pick.clone();
    let mut do_restore = false;
    let mut do_test = false;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !busy && !target.trim().is_empty(),
                egui::Button::new(format!("Restore {what}")),
            )
            .clicked()
        {
            do_restore = true;
        }
        if ui
            .add_enabled(!busy, egui::Button::new("Test restore"))
            .on_hover_text("Restore 50 random files in memory and compare them with the originals")
            .clicked()
        {
            do_test = true;
        }
        if !pick.is_empty() && ui.button("Select everything").clicked() {
            app.restore.pick.clear();
        }
    });
    if do_restore {
        let _ = start_restore(app, ctx);
    }
    if do_test {
        let _ = start_test(app, ctx);
    }
}

/// Restore the chosen item (or everything) of the selected snapshot into
/// the target folder, in the background.
pub fn start_restore(app: &mut App, ctx: &egui::Context) -> Result<String, String> {
    let v = &app.restore;
    let (Some(repo), Some(sel)) = (v.loaded_repo.clone(), v.selected) else {
        return Err("open a backup destination and select a snapshot first".into());
    };
    if v.target.trim().is_empty() {
        return Err("choose a folder to restore to".into());
    }
    let (snap_id, snap) = v.snaps[sel].clone();
    let target = PathBuf::from(v.target.trim());
    let pick = v.pick.clone();
    let what = if pick.is_empty() {
        "everything".to_string()
    } else {
        format!("'{pick}'")
    };
    app.spawn(ctx, format!("Restoring {what}"), None, move |set, _| {
        let r = (|| {
            let repo = Repo::open(&repo).map_err(|e| e.to_string())?;
            let only = (!pick.is_empty()).then_some(pick.as_str());
            let st = restore::restore(&repo, &snap, &target, only, &mut |s, cur| {
                set(format!(
                    "{} files, {}  {cur}",
                    s.files,
                    human_bytes(s.bytes)
                ))
            })
            .map_err(|e| e.to_string())?;
            let msg = format!(
                "Restored {} files ({}) from snapshot {} to {}",
                st.files,
                human_bytes(st.bytes),
                &snap_id[..8],
                target.display()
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
                set(format!("file {i} of {n}  {cur}"))
            })
            .map_err(|e| e.to_string())?;
            let msg = format!(
                "Test restore: {} files checked, {} identical, {} changed since the backup, {} no longer on disk",
                t.checked, t.identical, t.changed_since, t.original_gone
            );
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
    let repo = PathBuf::from(app.restore.repo.trim());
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
                    set(format!("chunk {d} of {n}"))
                }
            })
            .map_err(|e| e.to_string())?;
            let msg = format!(
                "{} snapshots, {} chunks referenced, {} stored, {} unused",
                r.snapshots, r.referenced, r.stored, r.unreferenced
            );
            if r.ok() {
                Ok(format!("Check OK: {msg}"))
            } else {
                Err(format!(
                    "Check FAILED: {} missing, {} damaged chunks, {} unreadable snapshots ({msg})",
                    r.missing.len(),
                    r.damaged.len(),
                    r.bad_snapshots.len()
                ))
            }
        })();
        Done::Message(r)
    });
}

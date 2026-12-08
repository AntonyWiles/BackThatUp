//! Two sections of the job editor: Decisions (what a mirror, update or
//! sync does in each case, how it compares and copies files, and the shared
//! option sets) and History (every run the job's history keeps).

use std::time::{Duration, Instant};

use btu_jobs::options::{Differ, EmptyDest, EmptySource, OnlyDest, OnlySource, SyncDeleted};
use btu_jobs::{Conflict, Kind, Options, SharedOptions, Store};
use btu_scan::human_bytes;
use egui::{self, Color32, RichText};

use super::editor::Editor;
use super::style::{self, MUTED, RED, icon};

/// A row: the case on the left, a drop-down of what to do on the right.
fn choice<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    case: &str,
    value: &mut T,
    all: &[T],
    words: fn(T) -> &'static str,
) {
    ui.label(RichText::new(case).strong());
    egui::ComboBox::from_id_salt(id)
        .width(520.0)
        .selected_text(words(*value))
        .show_ui(ui, |ui| {
            for v in all {
                ui.selectable_value(value, *v, words(*v));
            }
        });
    ui.end_row();
}

/// Use shared options, or the job's own; make, rename and delete sets.
fn shared_card(ed: &mut Editor, others_using: &[(String, String)], ui: &mut egui::Ui) {
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::LAYERS, "Shared settings");
        ui.label(
            RichText::new(
                "A shared set holds the decisions, compare, copy and history options below for several jobs: \
                 changing it changes every job that uses it.",
            )
            .size(11.5)
            .color(MUTED()),
        );
        ui.add_space(4.0);
        let sets: Vec<String> =
            ed.shared_sets.as_ref().map(|v| v.iter().map(|s| s.name.clone()).collect()).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Use");
            let shown = ed.shared_options.clone().unwrap_or_else(|| "This job's own settings".into());
            egui::ComboBox::from_id_salt("shared_set")
                .width(260.0)
                .selected_text(shown)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut ed.shared_options, None, "This job's own settings");
                    for n in &sets {
                        ui.selectable_value(&mut ed.shared_options, Some(n.clone()), n);
                    }
                });
            if style::button(ui, icon::ADD, "New").on_hover_text("A new shared set, starting from the settings shown").clicked() {
                ed.set_renaming = Some(false);
                ed.set_name.clear();
            }
            if ed.shared_options.is_some() {
                if style::button(ui, icon::RENAME, "Rename").clicked() {
                    ed.set_renaming = Some(true);
                    ed.set_name = ed.shared_options.clone().unwrap_or_default();
                }
                if style::danger(ui, false, icon::DELETE, "Delete").clicked()
                    && let Some(n) = ed.shared_options.take()
                    && let Some(v) = ed.shared_sets.as_mut()
                {
                    // The job keeps the set's settings as its own.
                    if let Some(s) = v.iter().find(|s| s.name == n) {
                        ed.options = s.options;
                    }
                    v.retain(|s| s.name != n);
                }
            }
        });
        if let Some(renaming) = ed.set_renaming {
            ui.horizontal(|ui| {
                ui.label(if renaming { "New name" } else { "Name" });
                let r = ui.add(egui::TextEdit::singleline(&mut ed.set_name).desired_width(220.0));
                let name = ed.set_name.trim().to_string();
                let taken = sets.iter().any(|s| s.eq_ignore_ascii_case(&name))
                    && !(renaming && ed.shared_options.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&name)));
                let ok = !name.is_empty() && !taken && !name.eq_ignore_ascii_case("none");
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (style::primary(ui, ok, icon::CHECK, "OK").clicked() || enter) && ok {
                    let options = ed.opts();
                    let v = ed.shared_sets.get_or_insert_with(Vec::new);
                    match (renaming, ed.shared_options.clone()) {
                        (true, Some(old)) => {
                            if let Some(s) = v.iter_mut().find(|s| s.name == old) {
                                s.name = name.clone();
                            }
                        }
                        _ => {
                            v.push(SharedOptions { name: name.clone(), options });
                        }
                    }
                    ed.shared_options = Some(name);
                    ed.set_renaming = None;
                }
                if style::button(ui, icon::CLOSE, "Cancel").clicked() {
                    ed.set_renaming = None;
                }
                if taken {
                    ui.colored_label(style::AMBER(), "a set has that name");
                }
            });
        }
        if let Some(n) = &ed.shared_options {
            let me = ed.original_name().unwrap_or_default().to_string();
            let others: Vec<&str> = others_using
                .iter()
                .filter(|(j, s)| s == n && *j != me)
                .map(|(j, _)| j.as_str())
                .collect();
            if !others.is_empty() {
                ui.label(
                    RichText::new(format!("Also used by {}: changes here change them too.", others.join(", ")))
                        .color(style::AMBER()),
                );
            }
        }
    });
}

/// The Decisions section.
pub fn show(ed: &mut Editor, others_using: &[(String, String)], ui: &mut egui::Ui) {
    shared_card(ed, others_using, ui);
    ui.add_space(10.0);
    let kind = ed.kind;
    let sync = kind == Kind::Sync;
    let mut conflict = ed.conflict;
    let o = ed.opts_mut();
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::SLIDERS, "What to do");
        egui::Grid::new("decisions_grid").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            let d = &mut o.decisions;
            if sync {
                choice(ui, "conflict", "A file changed on both sides", &mut conflict, &Conflict::ALL, Conflict::words);
                choice(
                    ui,
                    "sync_deleted",
                    "A file deleted on one side",
                    &mut d.sync_deleted,
                    SyncDeleted::ALL,
                    SyncDeleted::words,
                );
                choice(
                    ui,
                    "empty_source",
                    "An empty folder on one side",
                    &mut d.empty_source,
                    EmptySource::ALL,
                    |v| match v {
                        EmptySource::Create => "make it on the other side",
                        EmptySource::Skip => "leave it out",
                    },
                );
            } else {
                choice(ui, "only_source", "A file only in the source", &mut d.only_source, OnlySource::ALL, OnlySource::words);
                choice(ui, "only_dest", "A file only in the destination", &mut d.only_dest, OnlyDest::ALL, |v| match v {
                    OnlyDest::Auto => "as the job type does",
                    other => other.words(),
                });
                choice(ui, "differ", "A file on both sides that differs", &mut d.differ, Differ::ALL, Differ::words);
                choice(
                    ui,
                    "empty_source",
                    "An empty folder only in the source",
                    &mut d.empty_source,
                    EmptySource::ALL,
                    EmptySource::words,
                );
                choice(
                    ui,
                    "empty_dest",
                    "A folder only in the destination, once empty",
                    &mut d.empty_dest,
                    EmptyDest::ALL,
                    EmptyDest::words,
                );
            }
        });
        if !sync && o.decisions.only_dest == OnlyDest::Auto {
            ui.label(
                RichText::new(if kind == Kind::Mirror {
                    "A mirror deletes it (into the undo folder when that is on)."
                } else {
                    "Copying new and changed files keeps it."
                })
                .size(11.5)
                .color(MUTED()),
            );
        }
        if !sync && (o.decisions.only_dest == OnlyDest::CopyBack || o.decisions.differ == Differ::Newer) {
            ui.colored_label(
                style::AMBER(),
                style::label(icon::WARNING, "This writes into the source folder too."),
            );
        }
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::EYE, "Compare");
        let c = &mut o.compare;
        style::switch_row(ui, &mut c.content, "", "Compare the contents of files of the same size");
        ui.label(
            RichText::new("Reads every such file on both sides each run, so it is slow. Off: size and modified time tell them apart.")
                .size(11.5)
                .color(MUTED()),
        );
        ui.horizontal(|ui| {
            ui.label("Modified times up to");
            ui.add(egui::DragValue::new(&mut c.tolerance_secs).range(0..=86_400));
            ui.label("seconds apart count as the same");
        });
        style::switch_row(ui, &mut c.ignore_dst, "", "Times exactly one hour apart count as the same (daylight saving)");
        style::switch_row(ui, &mut c.fat, "", "Allow 2 seconds for FAT and exFAT drives");
    });
    ui.add_space(10.0);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::COPY, "Copy and delete");
        let k = &mut o.copy;
        style::switch_row(ui, &mut k.attributes, "", "Keep read-only, hidden and system attributes");
        style::switch_row(ui, &mut k.created, "", "Keep the created time");
        style::switch_row(ui, &mut k.permissions, "", "Copy permissions (who may open the file)");
        ui.horizontal(|ui| {
            ui.label("Try a locked file");
            ui.add(egui::DragValue::new(&mut k.retries).range(0..=100));
            ui.label("more times,");
            ui.add_enabled(k.retries > 0, egui::DragValue::new(&mut k.retry_wait).range(0..=3600));
            ui.label("seconds apart");
        });
    });
    ed.conflict = conflict;
    ui.add_space(10.0);
    let lines = describe(ed);
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::INFO, "What this job does");
        for l in lines {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("•").color(MUTED()));
                ui.label(l);
            });
        }
    });
}

/// The job in plain words, case by case.
fn describe(ed: &Editor) -> Vec<String> {
    let o = ed.opts();
    let d = o.decisions;
    let mut v = Vec::new();
    let dest = if ed.destination.trim().is_empty() { "the destination".to_string() } else { ed.destination.trim().to_string() };
    if let Some(w) = btu_jobs::volume::describe(&ed.destination) {
        v.push(format!("The destination is on {w}."));
    }
    if ed.kind == Kind::Sync {
        v.push(format!("Changes on either side are carried to the other ({dest})."));
        v.push(format!("A file changed on both sides: {}.", ed.conflict.words()));
        v.push(format!("A file deleted on one side: {}.", d.sync_deleted.words()));
    } else {
        v.push(format!("Files are copied from the source to {dest}."));
        v.push(format!("A file only in the source: {}.", d.only_source.words()));
        let only_dest = match d.only_dest {
            OnlyDest::Auto if ed.kind == Kind::Mirror => OnlyDest::Delete.words(),
            OnlyDest::Auto => OnlyDest::Keep.words(),
            other => other.words(),
        };
        v.push(format!("A file only in the destination: {only_dest}."));
        v.push(format!("A file on both sides that differs: {}.", d.differ.words()));
        v.push(format!("An empty folder only in the source: {}.", d.empty_source.words()));
    }
    if ed.keep_deleted {
        v.push("Files deleted or replaced are moved to the .btu-deleted folder first.".into());
    }
    v.push(if o.compare.content {
        "Files of the same size are compared byte by byte.".into()
    } else {
        "Files are compared by size and modified time.".into()
    });
    if o.copy.retries > 0 {
        v.push(format!("A locked file is tried {} more times, {} s apart.", o.copy.retries, o.copy.retry_wait));
    }
    if !ed.new_items.is_empty() {
        v.push(format!("{} folders take only some new files or folders (see What to back up).", ed.new_items.len()));
    }
    v.push(match &ed.shared_options {
        Some(n) => format!("These settings are the shared set '{n}'."),
        None => "These settings are the job's own.".into(),
    });
    v
}

/// "45 s", "12 min", "3 h 5 min".
pub(super) fn took(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        _ => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
    }
}

/// A cell of the history table.
fn cell(ui: &mut egui::Ui, text: impl Into<RichText>) {
    ui.add(egui::Label::new(text.into()).truncate());
}

/// The History section: every run kept, newest first.
pub fn history(ed: &mut Editor, store: &Store, ui: &mut egui::Ui) {
    let Some(name) = ed.original_name().map(str::to_string) else {
        ui.label(RichText::new("Save the job first: its runs show here.").color(MUTED()));
        return;
    };
    let stale = match &ed.history {
        Some((n, _, at)) => *n != name || at.elapsed() > Duration::from_secs(5),
        None => true,
    };
    if stale {
        ed.history = Some((name.clone(), store.runs(&name), Instant::now()));
    }
    let mut clear = false;
    ui.horizontal(|ui| {
        let o: &mut Options = ed.opts_mut();
        ui.label("Runs to keep");
        ui.add(egui::DragValue::new(&mut o.keep_runs).range(0..=10_000));
        ui.label(RichText::new("(fewer takes effect when the job is saved)").size(11.5).color(MUTED()));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if style::danger(ui, false, icon::DELETE, "Clear history").clicked() {
                clear = true;
            }
            if style::button(ui, icon::REFRESH, "Refresh").clicked() {
                ed.history = None;
            }
        });
    });
    if clear {
        let _ = store.trim_runs(&name, 0);
        ed.history = None;
        return;
    }
    let runs = ed.history.as_ref().map(|h| h.1.clone()).unwrap_or_default();
    if runs.is_empty() {
        ui.add_space(10.0);
        ui.label(RichText::new("No runs yet.").color(MUTED()));
        return;
    }
    ui.add_space(6.0);
    let free = |f: Option<u64>| f.map(human_bytes).unwrap_or_default();
    egui::ScrollArea::both().id_salt("history_table").auto_shrink([false, false]).show(ui, |ui| {
        egui::Grid::new("history_grid").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
            for h in [
                "Run", "Result", "Type", "Took", "Computer", "User", "Source", "Source serial", "Source free",
                "Destination", "Destination serial", "Destination free", "Changed", "Unchanged", "By date",
                "By size", "Only in source", "Only in destination", "Deleted", "Written", "Summary",
            ] {
                ui.label(RichText::new(h).strong().size(11.5));
            }
            ui.end_row();
            for r in &runs {
                cell(ui, btu_core::time::format(r.started));
                if r.ok {
                    cell(ui, RichText::new(style::label(icon::DONE, "Success")).color(style::GREEN()));
                } else {
                    cell(ui, RichText::new(style::label(icon::ERROR, "Failure")).color(RED()));
                }
                cell(ui, r.kind.map(|k| super::editor::kind_word(k).1).unwrap_or(""));
                cell(ui, took(r.finished.saturating_sub(r.started)));
                let i = r.info.clone().unwrap_or_default();
                cell(ui, i.computer);
                cell(ui, i.user);
                cell(ui, i.source);
                cell(ui, i.source_serial);
                cell(ui, free(i.source_free));
                cell(ui, i.dest);
                cell(ui, i.dest_serial);
                cell(ui, free(i.dest_free));
                match &r.counts {
                    Some(c) => {
                        for n in [c.changed, c.unchanged, c.by_date, c.by_size, c.only_source, c.only_dest, c.deleted] {
                            cell(ui, super::details::group(n));
                        }
                        cell(ui, human_bytes(c.bytes));
                    }
                    None => {
                        for _ in 0..8 {
                            cell(ui, "");
                        }
                    }
                }
                ui.add(egui::Label::new(RichText::new(&r.summary).color(if r.ok { MUTED() } else { Color32::from_rgb(230, 120, 110) })))
                    .on_hover_text(&r.summary);
                ui.end_row();
            }
        });
    });
}

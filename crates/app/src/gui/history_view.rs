//! The Home page's history: every folder and file opened and every change
//! made in the file views, newest first, one tight row each under a
//! heading per day. Rows open, show their folder, and have the file menu
//! (cut, copy, delete...) plus "Remove from history".

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use egui::{self, Key, Rect, RichText, Sense, Stroke, vec2};

use super::explorer::{self, Act, DragFiles};
use super::style::{self, ACCENT, ACCENT_BG, BORDER, HOVER, MUTED, TEXT, icon};
use super::{App, Tab, now_secs, prefs};
use crate::history::{Entry, Kind};

const ROW: f32 = 24.0;

/// Which entries the list shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Show {
    #[default]
    All,
    Folders,
    Files,
    Changes,
}

impl Show {
    fn keeps(self, e: &Entry) -> bool {
        match self {
            Show::All => true,
            Show::Folders => e.kind == Kind::Folder,
            Show::Files => e.kind == Kind::File,
            Show::Changes => !e.kind.is_open(),
        }
    }
}

/// A line of the list.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Line {
    /// A day's heading (the day's number since 1970, and its first entry's time).
    Day(u64),
    /// An entry, by index into the history.
    Item(usize),
}

#[derive(Default)]
pub struct View {
    filter: String,
    show: Show,
    /// Selected entries, by id.
    sel: HashSet<u64>,
    /// Where a Shift-click range starts.
    anchor: Option<u64>,
    /// The lines for (history generation, filter, show).
    lines: Vec<Line>,
    built: Option<(u64, String, Show)>,
    /// Whether a path is there, and when that was looked at.
    exists: HashMap<String, (bool, Instant)>,
}

/// What a click or menu asked for.
enum Do {
    Ex(Act),
    Forget(HashSet<u64>),
}

fn name_of(path: &str) -> &str {
    let t = path.trim_end_matches('\\');
    match t.rfind('\\') {
        Some(i) if i + 1 < t.len() => &t[i + 1..],
        _ => path,
    }
}

fn parent_of(path: &str) -> Option<&str> {
    let t = path.trim_end_matches('\\');
    let i = t.rfind('\\')?;
    // `C:\x` -> `C:\`
    Some(if i == 2 && t.as_bytes().get(1) == Some(&b':') { &path[..3] } else { &t[..i] })
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const MONTHS_LONG: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

fn local(t: u64) -> Option<btu_core::time::Local> {
    btu_core::time::Local::of(t)
}

fn local_day(t: u64) -> u64 {
    local(t).map_or(t / 86_400, |l| l.days().max(0) as u64)
}

/// `7 Dec 2026  14:32:05`
fn when(t: u64) -> String {
    match local(t) {
        Some(l) => format!(
            "{} {} {}  {:02}:{:02}:{:02}",
            l.day,
            MONTHS[(l.month as usize).clamp(1, 12) - 1],
            l.year,
            l.hour,
            l.minute,
            l.second
        ),
        None => btu_core::time::format(t),
    }
}

/// A day's heading: `Today`, `Yesterday`, else `Friday 4 December 2026`.
fn day_title(t: u64, now: u64) -> String {
    let (d, today) = (local_day(t), local_day(now));
    let Some(l) = local(t) else { return btu_core::time::format(t) };
    let long = format!(
        "{} {} {} {}",
        WEEKDAYS[(l.days() + 3).rem_euclid(7) as usize],
        l.day,
        MONTHS_LONG[(l.month as usize).clamp(1, 12) - 1],
        l.year
    );
    match today.saturating_sub(d) {
        0 if d == today => format!("Today  \u{2022}  {long}"),
        1 => format!("Yesterday  \u{2022}  {long}"),
        _ => long,
    }
}

/// The lines to show, newest first, with a heading before each day.
fn build(entries: &[Entry], filter: &str, show: Show) -> Vec<Line> {
    let f = filter.trim().to_lowercase();
    let mut lines = Vec::new();
    let mut last_day = None;
    for (i, e) in entries.iter().enumerate().rev() {
        if !show.keeps(e) {
            continue;
        }
        if !f.is_empty() && !e.path.to_lowercase().contains(&f) && !e.to.as_deref().is_some_and(|t| t.to_lowercase().contains(&f)) {
            continue;
        }
        let d = local_day(e.t);
        if last_day != Some(d) {
            last_day = Some(d);
            lines.push(Line::Day(e.t));
        }
        lines.push(Line::Item(i));
    }
    lines
}

impl View {
    /// Whether `path` is there, looked at again every few seconds.
    fn there(&mut self, path: &str) -> bool {
        if let Some((b, at)) = self.exists.get(path)
            && at.elapsed() < Duration::from_secs(3)
        {
            return *b;
        }
        let b = btu_shell::disk_path(path).exists();
        if self.exists.len() > 5000 {
            self.exists.clear();
        }
        self.exists.insert(path.to_string(), (b, Instant::now()));
        b
    }

    fn click(&mut self, id: u64, ids_in_order: &[u64], m: egui::Modifiers) {
        if m.shift
            && let Some(a) = self.anchor
            && let (Some(x), Some(y)) = (ids_in_order.iter().position(|&i| i == a), ids_in_order.iter().position(|&i| i == id))
        {
            let (lo, hi) = (x.min(y), x.max(y));
            if !m.command {
                self.sel.clear();
            }
            self.sel.extend(&ids_in_order[lo..=hi]);
            return;
        }
        if m.command {
            if !self.sel.remove(&id) {
                self.sel.insert(id);
            }
        } else {
            self.sel = HashSet::from([id]);
        }
        self.anchor = Some(id);
    }
}

/// The history part of the Home page: its bar and the list, filling `ui`.
pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let mut todo: Vec<Do> = Vec::new();
    let now = now_secs();
    let total = app.history.entries().len();

    // The bar: title, what to show, filter, settings.
    ui.horizontal(|ui| {
        ui.set_min_height(28.0);
        ui.label(RichText::new("History").size(15.0).family(style::semibold()));
        ui.label(RichText::new(format!("{total} entries")).color(MUTED()).size(12.0));
        ui.add_space(10.0);
        style::segmented(
            ui,
            &mut app.home.show,
            &[
                (Show::All, "", "All"),
                (Show::Folders, icon::FOLDER, "Folders"),
                (Show::Files, icon::FILE, "Files"),
                (Show::Changes, icon::RENAME, "Changes"),
            ],
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if style::button(ui, icon::SETTINGS, "History settings").clicked() {
                app.prefs.section = prefs::Section::History;
                app.tab = Tab::Settings;
            }
            if !app.home.filter.is_empty() && style::icon_button(ui, icon::CLOSE, "Clear the filter").clicked() {
                app.home.filter.clear();
            }
            ui.add(egui::TextEdit::singleline(&mut app.home.filter).desired_width(200.0));
            ui.label(RichText::new(icon::SEARCH).color(MUTED()));
            ui.label(RichText::new("Filter").color(MUTED()));
        });
    });
    if !app.settings.history.on {
        ui.label(RichText::new("History is turned off; nothing new is recorded. Turn it on in History settings.").color(style::AMBER()));
    }
    ui.add_space(4.0);

    let key = (app.history.generation, app.home.filter.clone(), app.home.show);
    if app.home.built.as_ref() != Some(&key) {
        app.home.lines = build(app.history.entries(), &app.home.filter, app.home.show);
        let live: HashSet<u64> = app.history.entries().iter().map(|e| e.id).collect();
        app.home.sel.retain(|i| live.contains(i));
        app.home.built = Some(key);
    }
    let lines = std::mem::take(&mut app.home.lines);
    let entries = app.history.entries();
    let ids_in_order: Vec<u64> = lines
        .iter()
        .filter_map(|l| match l {
            Line::Item(i) => Some(entries[*i].id),
            Line::Day(_) => None,
        })
        .collect();

    // Column widths: name, full path (fills), what, when.
    let full = ui.available_width();
    let (what_w, when_w) = (96.0, 168.0);
    let name_w = ((full - what_w - when_w) * 0.3).clamp(140.0, 340.0);
    let path_w = (full - name_w - what_w - when_w).max(120.0);
    let head = |ui: &mut egui::Ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(full, 22.0), Sense::hover());
        let p = ui.painter();
        let mut x = rect.left() + 34.0;
        for (t, w) in [("Name", name_w - 34.0), ("Full path", path_w), ("What", what_w), ("Date and time", when_w)] {
            p.text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, t, egui::FontId::proportional(12.0), MUTED());
            x += w;
        }
        p.hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, BORDER()));
    };
    head(ui);

    if lines.is_empty() {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            let text = if total == 0 {
                "Nothing yet. Folders and files you open here, and files you copy, move, rename or delete, are listed here."
            } else {
                "Nothing matches."
            };
            ui.label(RichText::new(text).color(MUTED()));
        });
        app.home.lines = lines;
        return;
    }

    let view = &mut app.home;
    let icons = &mut app.icons;
    let pins = &app.settings.pins;
    egui::ScrollArea::vertical().id_salt("home_history").auto_shrink([false, false]).show_rows(ui, ROW, lines.len(), |ui, range| {
        for li in range {
            let (rect, r) = ui.allocate_exact_size(vec2(full, ROW), Sense::click_and_drag());
            let p = ui.painter().clone();
            let e = match lines[li] {
                Line::Day(t) => {
                    p.text(
                        egui::pos2(rect.left() + 6.0, rect.center().y + 2.0),
                        egui::Align2::LEFT_CENTER,
                        day_title(t, now),
                        egui::FontId::new(12.5, style::semibold()),
                        ACCENT(),
                    );
                    continue;
                }
                Line::Item(i) => &entries[i],
            };
            let target = e.target().to_string();
            let there = e.kept() && view.there(&target);
            let selected = view.sel.contains(&e.id);
            if selected {
                p.rect_filled(rect, 4, ACCENT_BG());
            } else if r.hovered() {
                p.rect_filled(rect, 4, HOVER().gamma_multiply(0.6));
            }
            let text_col = if there { TEXT() } else { MUTED() };
            let font = egui::FontId::proportional(13.0);
            let small = egui::FontId::proportional(12.5);
            // Icon and name.
            let ir = Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), vec2(16.0, 16.0));
            icons.paint(&p, ir, &target, e.dir, false);
            if !there {
                p.rect_filled(ir, 0, style::BG().gamma_multiply(0.5));
            }
            let name_rect = Rect::from_min_max(rect.left_top() + vec2(34.0, 0.0), egui::pos2(rect.left() + name_w - 8.0, rect.bottom()));
            let gal = p.layout_no_wrap(name_of(&target).to_string(), font.clone(), text_col);
            let at = egui::pos2(name_rect.left(), rect.center().y - gal.size().y / 2.0);
            let w = gal.size().x;
            p.with_clip_rect(name_rect).galley(at, gal, text_col);
            if !there {
                p.with_clip_rect(name_rect).hline(at.x..=at.x + w.min(name_rect.width()), rect.center().y, Stroke::new(1.0, MUTED()));
            }
            // Full path, a link to where it is; where it came from after it.
            let path_rect = Rect::from_min_size(egui::pos2(rect.left() + name_w, rect.top()), vec2(path_w - 8.0, ROW));
            let mut job = egui::text::LayoutJob::default();
            job.append(&target, 0.0, egui::TextFormat::simple(small.clone(), if there { TEXT() } else { MUTED() }));
            if let Some(from) = e.to.as_ref().map(|_| e.path.as_str()) {
                job.append(&format!("   \u{2190} {from}"), 0.0, egui::TextFormat::simple(small.clone(), MUTED()));
            }
            let gal = p.layout_job(job);
            let link_w = p.layout_no_wrap(target.clone(), small.clone(), TEXT()).size().x.min(path_rect.width());
            let at = egui::pos2(path_rect.left(), rect.center().y - gal.size().y / 2.0);
            p.with_clip_rect(path_rect).galley(at, gal, TEXT());
            let link = Rect::from_min_size(egui::pos2(path_rect.left(), rect.top() + 3.0), vec2(link_w, ROW - 6.0));
            let lr = ui.interact(link, egui::Id::unique(("hist_link", e.id)), Sense::click());
            if lr.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                p.hline(link.x_range(), link.bottom() - 2.0, Stroke::new(1.0, ACCENT()));
            }
            let mut hover = format!("{target}\n{} {}", e.kind.label(), when(e.t));
            if e.to.is_some() {
                hover = format!("{target}\n{} from {}\n{}", e.kind.label(), e.path, when(e.t));
            }
            if !there {
                hover.push_str(if e.kept() { "\nNot there any more" } else { "\nNo longer there" });
            }
            if lr.on_hover_text(format!("Show in its folder\n{hover}")).clicked() {
                todo.push(Do::Ex(Act::Locate(target.clone())));
            }
            // What and when.
            let mut x = rect.left() + name_w + path_w;
            let (what, col) = match e.kind {
                Kind::Folder | Kind::File => ("Opened", MUTED()),
                Kind::Recycled | Kind::Deleted => (e.kind.label(), style::RED()),
                Kind::Created => (e.kind.label(), style::GREEN()),
                _ => (e.kind.label(), style::AMBER()),
            };
            p.with_clip_rect(Rect::from_min_size(egui::pos2(x, rect.top()), vec2(what_w, ROW))).text(
                egui::pos2(x + 2.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                what,
                small.clone(),
                col,
            );
            x += what_w;
            p.with_clip_rect(Rect::from_min_size(egui::pos2(x, rect.top()), vec2(when_w, ROW))).text(
                egui::pos2(x + 2.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                when(e.t),
                small.clone(),
                MUTED(),
            );

            // Clicks.
            if r.clicked() {
                view.click(e.id, &ids_in_order, ui.input(|i| i.modifiers));
            }
            if r.secondary_clicked() && !selected {
                view.sel = HashSet::from([e.id]);
                view.anchor = Some(e.id);
            }
            if r.double_clicked() && there {
                todo.push(Do::Ex(Act::Open(vec![target.clone()])));
            }
            if r.middle_clicked() && there && e.dir {
                todo.push(Do::Ex(Act::NewTab(target.clone())));
            }
            // The selection (or this row): its entries, and the paths still there.
            let picked: Vec<&Entry> = if view.sel.contains(&e.id) {
                ids_in_order.iter().filter(|i| view.sel.contains(i)).filter_map(|i| entries.iter().find(|x| x.id == *i)).collect()
            } else {
                vec![e]
            };
            if r.dragged() && there {
                let paths: Vec<String> = picked.iter().filter(|x| x.kept()).map(|x| x.target().to_string()).collect();
                r.dnd_set_drag_payload(DragFiles(paths));
            }
            let r = r.on_hover_text_at_pointer(hover);
            let paths: Vec<String> = {
                let mut seen = HashSet::new();
                picked.iter().filter(|x| x.kept()).map(|x| x.target().to_string()).filter(|p| seen.insert(p.to_lowercase())).collect()
            };
            let all_there = !paths.is_empty() && paths.iter().all(|p| btu_shell::disk_path(p).exists());
            // Shift+right-click: Windows' own menu, when there is something
            // on disk for it; otherwise ours.
            if all_there && explorer::shift_right_click(&r) {
                todo.push(Do::Ex(Act::ShellMenu(paths)));
                continue;
            }
            r.context_menu(|ui| {
                ui.set_min_width(230.0);
                let one = picked.len() == 1;
                let mut item = |ui: &mut egui::Ui, on: bool, ic: &str, text: &str, d: Do| {
                    if ui.add_enabled(on, egui::Button::new(format!("{ic}   {text}"))).clicked() {
                        todo.push(d);
                        ui.close();
                    }
                };
                item(ui, all_there, icon::OPEN_FOLDER, "Open", Do::Ex(Act::Open(paths.clone())));
                let parent_there = parent_of(&target).is_some_and(|d| btu_shell::disk_path(d).is_dir());
                item(ui, one && parent_there, icon::FOLDER, "Open file location", Do::Ex(Act::Locate(target.clone())));
                if e.dir {
                    item(ui, one && there, icon::ADD, "Open in new tab", Do::Ex(Act::NewTab(target.clone())));
                    item(ui, one && there, icon::SPLIT, "Open in other pane", Do::Ex(Act::OtherPane(target.clone())));
                } else {
                    item(ui, one && there, icon::OPEN_WITH, "Open with...", Do::Ex(Act::OpenWith(target.clone())));
                }
                ui.separator();
                item(ui, all_there, icon::CUT, "Cut", Do::Ex(Act::Clip(paths.clone(), true)));
                item(ui, all_there, icon::COPY, "Copy", Do::Ex(Act::Clip(paths.clone(), false)));
                if e.dir {
                    item(ui, one && there, icon::PASTE, "Paste into folder", Do::Ex(Act::Paste(target.clone())));
                }
                let all_paths: Vec<String> = picked.iter().map(|x| x.target().to_string()).collect();
                item(ui, true, icon::LINK, "Copy as path", Do::Ex(Act::CopyPath(all_paths)));
                ui.separator();
                item(ui, all_there, icon::DELETE, "Delete", Do::Ex(Act::Delete(paths.clone(), true)));
                item(
                    ui,
                    true,
                    icon::CLOSE,
                    if one { "Remove from history" } else { "Remove these from history" },
                    Do::Forget(picked.iter().map(|x| x.id).collect()),
                );
                if e.dir && one && there {
                    ui.separator();
                    if pins.iter().any(|p| p.eq_ignore_ascii_case(&target)) {
                        item(ui, true, icon::UNPIN, "Unpin from sidebar", Do::Ex(Act::Unpin(target.clone())));
                    } else {
                        item(ui, true, icon::PIN, "Pin to sidebar", Do::Ex(Act::Pin(target.clone())));
                    }
                }
                ui.separator();
                item(ui, one && there, icon::INFO, "Properties", Do::Ex(Act::Properties(target.clone())));
                ui.separator();
                item(ui, all_there, icon::MORE, "More options", Do::Ex(Act::ShellMenu(paths.clone())));
            });
        }
    });
    if ui.input(|i| i.key_pressed(Key::Escape)) {
        app.home.sel.clear();
    }
    app.home.lines = lines;

    for d in todo {
        match d {
            Do::Ex(a) => match explorer::apply(app, ctx, a) {
                Ok(Some(m)) => app.toast(m, true),
                Ok(None) => {}
                Err(e) => app.toast(e, false),
            },
            Do::Forget(ids) => match app.history.remove(&ids) {
                Ok(n) => app.toast(if n == 1 { "Removed from history".to_string() } else { format!("{n} entries removed from history") }, true),
                Err(e) => app.toast(e, false),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_parents() {
        assert_eq!(name_of(r"C:\a\b.txt"), "b.txt");
        assert_eq!(name_of(r"C:\a\"), "a");
        assert_eq!(parent_of(r"C:\a\b.txt"), Some(r"C:\a"));
        assert_eq!(parent_of(r"C:\a"), Some(r"C:\"));
        assert_eq!(parent_of(r"C:\"), None);
    }

    #[test]
    fn lines_are_newest_first_under_day_headings() {
        // Noon UTC on two days in a row.
        let t = 1_796_126_400;
        let es = vec![
            Entry::new(t, Kind::Folder, r"C:\A", None, true),
            Entry::new(t + 60, Kind::Copied, r"C:\A\x.txt", Some(r"D:\x.txt".into()), false),
            Entry::new(t + 86_400, Kind::File, r"C:\A\y.txt", None, false),
        ];
        let l = build(&es, "", Show::All);
        assert_eq!(l, [Line::Day(t + 86_400), Line::Item(2), Line::Day(t + 60), Line::Item(1), Line::Item(0)]);
        // The filter matches where a copy went too.
        assert_eq!(build(&es, "d:\\", Show::All), [Line::Day(t + 60), Line::Item(1)]);
        assert_eq!(build(&es, "", Show::Changes), [Line::Day(t + 60), Line::Item(1)]);
        assert_eq!(build(&es, "", Show::Folders), [Line::Day(t), Line::Item(0)]);
    }
}

//! Tags in the window: the shared store every view looks up, the Tags
//! section of the sidebar, the Tags menu on files and folders, the tags
//! column's look, and the Settings page's tag list.
//!
//! A tag's items open like a folder whose path is `tag:<id>`
//! ([`view_dir`]): a list of every file and folder with the tag, from any
//! drive.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use egui::{self, Color32, Rect, RichText, Sense, Stroke, vec2};

use super::chrome::{self, Deco, Glyph};
use super::explorer::Act;
use super::style::{self, MUTED, TEXT, icon};
use super::App;
pub use crate::tags::{PALETTE, Tag, Tags};
use crate::settings::TAG_VIEW;

#[derive(Default)]
struct State {
    path: Option<PathBuf>,
    tags: Tags,
    /// Goes up on every change, so views showing tags know to look again.
    generation: u64,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Load `tags.json` from the job file's folder (once).
pub fn init(dir: &Path) {
    let mut s = state();
    if s.path.is_some() {
        return;
    }
    let p = dir.join("tags.json");
    s.tags = Tags::load(&p);
    s.path = Some(p);
    s.generation += 1;
}

/// Look at the tags.
pub fn read<R>(f: impl FnOnce(&Tags) -> R) -> R {
    f(&state().tags)
}

/// Change the tags and save them.
pub fn edit<R>(f: impl FnOnce(&mut Tags) -> R) -> Result<R, String> {
    let mut s = state();
    let before = s.tags.clone();
    let r = f(&mut s.tags);
    if s.tags == before {
        return Ok(r);
    }
    s.generation += 1;
    if let Some(p) = s.path.clone() {
        s.tags.save(&p)?;
    }
    Ok(r)
}

/// Make a tag; its id.
pub fn create(name: &str, color: Option<[u8; 3]>) -> Result<u32, String> {
    edit(|t| t.create(name, color)).and_then(|r| r)
}

pub fn generation() -> u64 {
    state().generation
}

/// Where a tag's items open, like a folder's path.
pub fn view_dir(id: u32) -> String {
    format!("{TAG_VIEW}{id}")
}

/// The tag a view shows, if it shows one ([`view_dir`]).
pub fn view_id(dir: &str) -> Option<u32> {
    dir.strip_prefix(TAG_VIEW)?.parse().ok()
}

pub fn is_view(dir: &str) -> bool {
    dir.starts_with(TAG_VIEW)
}

/// A tag view's title: its tag's name.
pub fn title(dir: &str) -> Option<String> {
    let id = view_id(dir)?;
    Some(read(|t| t.get(id).map(|t| t.name.clone())).unwrap_or_else(|| "Deleted tag".into()))
}

pub fn color(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// A tag view's colour (grey once the tag is gone).
pub fn view_color(dir: &str) -> Option<Color32> {
    let id = view_id(dir)?;
    Some(read(|t| t.get(id).map(|t| color(t.color))).unwrap_or(MUTED()))
}

/// A tag's glyph, in its colour, filling `rect`.
pub fn paint_glyph(p: &egui::Painter, rect: Rect, c: Color32) {
    p.text(rect.center(), egui::Align2::CENTER_CENTER, icon::TAG, egui::FontId::proportional(rect.height().min(16.0) - 1.0), c);
}

/// A row of small dots, one per tag, from `at` (left centre) to the right;
/// the width used.
pub fn paint_dots(p: &egui::Painter, at: egui::Pos2, tags: &[Tag]) -> f32 {
    let r = 4.0;
    let mut x = at.x + r;
    for t in tags.iter().take(6) {
        p.circle_filled(egui::pos2(x, at.y), r, color(t.color));
        x += r * 2.0 + 3.0;
    }
    if tags.is_empty() { 0.0 } else { x - at.x - 3.0 - r }
}

/// The tags column's cell: each tag a coloured pill with its name, as
/// many as fit.
pub fn paint_pills(p: &egui::Painter, rect: Rect, tags: &[Tag]) {
    let clip = p.with_clip_rect(rect);
    let mut x = rect.left() + 8.0;
    let h = 18.0_f32.min(rect.height() - 4.0);
    for t in tags {
        let c = color(t.color);
        let g = p.layout_no_wrap(t.name.clone(), egui::FontId::proportional(11.5), TEXT());
        let w = g.size().x + 22.0;
        let pill = Rect::from_min_size(egui::pos2(x, rect.center().y - h / 2.0), vec2(w, h));
        clip.rect_filled(pill, h / 2.0, c.gamma_multiply(0.22));
        clip.rect_stroke(pill, h / 2.0, Stroke::new(1.0, c.gamma_multiply(0.6)), egui::StrokeKind::Inside);
        clip.circle_filled(egui::pos2(pill.left() + 9.0, pill.center().y), 3.5, c);
        clip.galley(egui::pos2(pill.left() + 16.0, pill.center().y - g.size().y / 2.0), g, TEXT());
        x += w + 4.0;
        if x > rect.right() {
            break;
        }
    }
}

/// Swatches of [`PALETTE`] and a picker for any colour; true if one was
/// picked.
pub fn color_picker(ui: &mut egui::Ui, rgb: &mut [u8; 3]) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
        for c in PALETTE {
            let (rect, r) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
            ui.painter().circle_filled(rect.center(), 8.0, color(c));
            if *rgb == c {
                ui.painter().circle_stroke(rect.center(), 9.5, Stroke::new(1.5, TEXT()));
            } else if r.hovered() {
                ui.painter().circle_stroke(rect.center(), 9.5, Stroke::new(1.0, MUTED()));
            }
            if r.clicked() {
                *rgb = c;
                changed = true;
            }
        }
        if ui.color_edit_button_srgb(rgb).on_hover_text("Any colour").changed() {
            changed = true;
        }
    });
    changed
}

/// Menus that stay open when clicked inside (typing a name, ticking
/// tags, picking colours); only a click elsewhere closes them.
fn keep_open() -> egui::containers::menu::MenuConfig {
    egui::containers::menu::MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
}

/// A submenu of a right-click menu that stays open while used.
fn sub_menu(ui: &mut egui::Ui, text: String, content: impl FnOnce(&mut egui::Ui)) {
    egui::containers::menu::SubMenuButton::new(text).config(keep_open()).ui(ui, content);
}

/// The Tags submenu of a right-click menu on `paths`: a tick for each tag
/// (ticked when every item has it), and a box to make a new one.
pub fn menu(ui: &mut egui::Ui, paths: &[String], acts: &mut Vec<Act>) {
    sub_menu(ui, format!("{}   Tags", icon::TAG), |ui| {
        ui.set_min_width(200.0);
        let all = read(|t| t.tags.iter().map(|g| (g.clone(), paths.iter().all(|p| t.has(p, g.id)))).collect::<Vec<_>>());
        for (t, on) in all {
            let mut tick = on;
            let r = ui.horizontal(|ui| {
                let r = ui.checkbox(&mut tick, "");
                let (dot, _) = ui.allocate_exact_size(vec2(12.0, 16.0), Sense::hover());
                ui.painter().circle_filled(dot.center(), 5.0, color(t.color));
                r | ui.add(egui::Label::new(&t.name).sense(Sense::click()))
            });
            if r.inner.clicked() {
                acts.push(Act::Tag(paths.to_vec(), t.id, !on));
            }
        }
        if ui.available_width() > 0.0 {
            ui.separator();
        }
        new_tag_box(ui, "item_menu_new_tag", |name| {
            acts.push(Act::NewTag(paths.to_vec(), name));
        });
    });
}

/// A box to type a new tag's name; `done` gets it when Enter is pressed
/// or Add clicked.
fn new_tag_box(ui: &mut egui::Ui, salt: &str, done: impl FnOnce(String)) {
    let id = egui::Id::unique(salt);
    let mut text: String = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    let mut go = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon::ADD).color(MUTED()));
        let r = ui.add(egui::TextEdit::singleline(&mut text).desired_width(130.0));
        go = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        go |= ui.add_enabled(!text.trim().is_empty(), egui::Button::new("New tag")).clicked();
    });
    if go && !text.trim().is_empty() {
        done(text.trim().to_string());
        text.clear();
        ui.close();
    }
    ui.data_mut(|d| d.insert_temp(id, text));
}

/// What the Tags section of the sidebar is in the middle of.
#[derive(Clone, Default)]
struct SideEdit {
    /// Renaming this tag, to this.
    rename: Option<(u32, String)>,
    /// Typing a new tag's name.
    new: Option<String>,
}

/// The Tags section's rows: a tag each (click to list its items, drop
/// files on it to tag them, right-click to change it), and New tag.
pub fn sidebar(ui: &mut egui::Ui, app: &mut App, here_dir: Option<&str>, acts: &mut Vec<Act>) {
    let eid = egui::Id::unique("side_tags_edit");
    let mut ed: SideEdit = ui.data(|d| d.get_temp(eid)).unwrap_or_default();
    let tags = read(|t| t.tags.iter().map(|g| (g.clone(), t.count(g.id))).collect::<Vec<_>>());
    let n = tags.len();
    let mut errors = Vec::new();
    for (k, (t, count)) in tags.into_iter().enumerate() {
        let dir = view_dir(t.id);
        if let Some((id, text)) = &mut ed.rename
            && *id == t.id
        {
            let row_h = app.settings.explorer.side_row_height();
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::hover());
            paint_glyph(ui.painter(), Rect::from_center_size(rect.left_center() + vec2(32.0, 0.0), vec2(16.0, 16.0)), color(t.color));
            let edit_r = Rect::from_min_max(rect.left_top() + vec2(44.0, 2.0), rect.right_bottom() - vec2(4.0, 2.0));
            let r = ui.put(edit_r, egui::TextEdit::singleline(text).id(eid.with("rename")));
            if !r.has_focus() && !r.lost_focus() {
                r.request_focus();
            }
            if r.lost_focus() {
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let name = text.clone();
                    if let Err(e) = edit(|tg| tg.rename(t.id, &name)).and_then(|r| r) {
                        errors.push(e);
                    }
                }
                ed.rename = None;
            }
            continue;
        }
        let sel = here_dir.is_some_and(|d| d.eq_ignore_ascii_case(&dir));
        let deco = Deco { right: (count > 0).then(|| (count.to_string(), MUTED())), ..Deco::default() };
        let row = chrome::side_row(ui, app, 0, None, sel, Glyph::Color(icon::TAG, color(t.color)), &t.name, Some(&dir), &deco);
        if row.r.clicked() {
            acts.push(Act::OpenTag(t.id, false));
        }
        if row.r.middle_clicked() {
            acts.push(Act::OpenTag(t.id, true));
        }
        if row.r.double_clicked() {
            ed.rename = Some((t.id, t.name.clone()));
        }
        if let Some(paths) = row.dropped {
            acts.push(Act::Tag(paths, t.id, true));
        }
        let r = row.r.on_hover_text(match count {
            0 => format!("{}: nothing tagged yet. Drop files here to tag them.", t.name),
            1 => format!("{}: 1 item", t.name),
            c => format!("{}: {c} items", t.name),
        });
        r.context_menu(|ui| {
            ui.set_min_width(200.0);
            super::explorer::menu_item(ui, acts, icon::ADD, "Open in new tab", Act::OpenTag(t.id, true));
            if ui.button(format!("{}   Rename", icon::RENAME)).clicked() {
                ed.rename = Some((t.id, t.name.clone()));
                ui.close();
            }
            sub_menu(ui, format!("{}   Colour", icon::COLOR), |ui| {
                let mut c = t.color;
                if color_picker(ui, &mut c) {
                    acts.push(Act::TagColor(t.id, c));
                }
            });
            if k > 0 && ui.button(format!("{}   Move up", icon::UP)).clicked() {
                acts.push(Act::TagMove(k, k - 1));
                ui.close();
            }
            if k + 1 < n && ui.button(format!("{}   Move down", icon::DOWN)).clicked() {
                acts.push(Act::TagMove(k, k + 1));
                ui.close();
            }
            ui.separator();
            let r = ui.button(format!("{}   Delete tag", icon::DELETE)).on_hover_text("Takes the tag off everything. The files and folders stay.");
            if r.clicked() {
                acts.push(Act::TagDelete(t.id));
                ui.close();
            }
            ui.separator();
            if ui.button(format!("{}   Tag settings", icon::SETTINGS)).clicked() {
                acts.push(Act::TagSettings);
                ui.close();
            }
        });
    }
    match &mut ed.new {
        Some(text) => {
            let row_h = app.settings.explorer.side_row_height();
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::hover());
            let next = read(|t| t.next_color());
            paint_glyph(ui.painter(), Rect::from_center_size(rect.left_center() + vec2(32.0, 0.0), vec2(16.0, 16.0)), color(next));
            let edit_r = Rect::from_min_max(rect.left_top() + vec2(44.0, 2.0), rect.right_bottom() - vec2(4.0, 2.0));
            let r = ui.put(edit_r, egui::TextEdit::singleline(text).id(eid.with("new")));
            if !r.has_focus() && !r.lost_focus() {
                r.request_focus();
            }
            if r.lost_focus() {
                if ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && !text.trim().is_empty()
                    && let Err(e) = create(text, None)
                {
                    errors.push(e);
                }
                ed.new = None;
            }
        }
        None => {
            let row = chrome::side_row(ui, app, 0, None, false, Glyph::Font(icon::ADD), "New tag", None, &Deco { dim: false, ..Deco::default() });
            if row.r.clicked() {
                ed.new = Some(String::new());
            }
        }
    }
    ui.data_mut(|d| d.insert_temp(eid, ed));
    for e in errors {
        app.toast(e, false);
    }
}

/// The Settings page's Tags card: every tag with its colour, name and how
/// many items have it; drag to reorder, add and delete.
pub fn settings(ui: &mut egui::Ui, app: &mut App) {
    let tags = read(|t| t.tags.iter().map(|g| (g.clone(), t.count(g.id))).collect::<Vec<_>>());
    let mut acts: Vec<Act> = Vec::new();
    let mut errors = Vec::new();
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::TAG, "Tags");
        ui.label(
            RichText::new(
                "Tag files and folders from their right-click menu, or drop them on a tag in the sidebar. \
                 Click a tag in the sidebar to list everything with it, from every drive. Drag the handles to reorder.",
            )
            .color(MUTED()),
        );
        ui.add_space(6.0);
        if tags.is_empty() {
            ui.label(RichText::new("No tags yet.").color(MUTED()));
        }
        let moved = style::reorder_rows(ui, "settings_tags", tags.len(), |ui, k| {
            let (t, count) = &tags[k];
            let mut c = t.color;
            let (dot, _) = ui.allocate_exact_size(vec2(18.0, 22.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 7.0, color(c));
            let colour = egui::containers::menu::MenuButton::new(RichText::new("Colour").size(12.0)).config(keep_open());
            colour.ui(ui, |ui| {
                if color_picker(ui, &mut c) {
                    acts.push(Act::TagColor(t.id, c));
                }
            });
            let nid = egui::Id::unique(("settings_tag_name", t.id));
            let mut name: String = ui.data(|d| d.get_temp(nid)).unwrap_or_else(|| t.name.clone());
            let r = ui.add(egui::TextEdit::singleline(&mut name).desired_width(220.0));
            if r.lost_focus() {
                if name.trim() != t.name
                    && let Err(e) = edit(|tg| tg.rename(t.id, &name)).and_then(|r| r)
                {
                    errors.push(e);
                }
                ui.data_mut(|d| d.remove::<String>(nid));
            } else if r.has_focus() {
                ui.data_mut(|d| d.insert_temp(nid, name));
            }
            let what = match count {
                0 => "nothing tagged".to_string(),
                1 => "1 item".to_string(),
                n => format!("{n} items"),
            };
            ui.add_sized(vec2(110.0, 22.0), egui::Label::new(RichText::new(what).color(MUTED())));
            if ui.button("Show").clicked() {
                acts.push(Act::OpenTag(t.id, true));
            }
            if ui.button(RichText::new(icon::DELETE)).on_hover_text("Delete the tag (the files and folders stay)").clicked() {
                acts.push(Act::TagDelete(t.id));
            }
        });
        if let Some((from, to)) = moved {
            acts.push(Act::TagMove(from, to));
        }
        ui.add_space(6.0);
        new_tag_box(ui, "settings_new_tag", |name| {
            if let Err(e) = create(&name, None) {
                errors.push(e);
            }
        });
    });
    for e in errors {
        app.toast(e, false);
    }
    let ctx = ui.ctx().clone();
    for a in acts {
        if let Err(e) = super::explorer::apply(app, &ctx, a) {
            app.toast(e, false);
        }
    }
}

/// Tags follow what file operations did: moved and renamed items keep
/// them, items deleted for good lose them.
pub fn follow(hist: &[crate::history::Entry]) {
    use crate::history::Kind;
    let _ = edit(|t| {
        for e in hist {
            match (e.kind, &e.to) {
                (Kind::Moved | Kind::Renamed, Some(to)) => t.moved(&e.path, to),
                (Kind::Deleted, _) => t.forget(&e.path),
                _ => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_views_by_id() {
        assert_eq!(view_dir(7), "tag:7");
        assert_eq!(view_id("tag:7"), Some(7));
        assert_eq!(view_id("tag:x"), None);
        assert_eq!(view_id(r"C:\tag:7"), None);
        assert!(is_view("tag:1") && !is_view(r"C:\"));
    }
}

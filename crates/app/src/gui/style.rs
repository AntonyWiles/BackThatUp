//! The look: Windows' own Segoe UI text and Fluent icons, one accent colour,
//! rounded controls, and the small widgets every tab shares (icon buttons,
//! chips, switches, segmented choices, day and time pickers).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Response,
    RichText, Sense, Stroke, TextStyle, Vec2,
};

/// Whether the light colours are in use (see [`set_light`]).
static LIGHT: AtomicBool = AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

/// The colours, each as (dark, light). Read through a function of the same
/// name, so the whole window follows the theme picked in Settings.
macro_rules! palette {
    ($($(#[$doc:meta])* $name:ident: $dark:expr, $light:expr;)*) => {$(
        $(#[$doc])*
        #[allow(non_snake_case)]
        #[inline]
        pub fn $name() -> Color32 {
            if is_light() { $light } else { $dark }
        }
    )*};
}

palette! {
    ACCENT: Color32::from_rgb(76, 141, 255), Color32::from_rgb(0, 95, 184);
    ACCENT_BG: Color32::from_rgb(34, 58, 102), Color32::from_rgb(204, 226, 248);
    GREEN: Color32::from_rgb(72, 192, 112), Color32::from_rgb(16, 124, 56);
    AMBER: Color32::from_rgb(240, 176, 52), Color32::from_rgb(176, 104, 0);
    RED: Color32::from_rgb(236, 88, 78), Color32::from_rgb(196, 43, 28);
    RED_BG: Color32::from_rgb(78, 36, 36), Color32::from_rgb(253, 224, 224);
    BG: Color32::from_rgb(25, 26, 29), Color32::from_rgb(249, 249, 250);
    NAV: Color32::from_rgb(20, 21, 23), Color32::from_rgb(238, 239, 242);
    SURFACE: Color32::from_rgb(34, 36, 40), Color32::from_rgb(255, 255, 255);
    SURFACE2: Color32::from_rgb(45, 48, 54), Color32::from_rgb(232, 234, 238);
    HOVER: Color32::from_rgb(56, 60, 68), Color32::from_rgb(218, 222, 228);
    BORDER: Color32::from_rgb(55, 59, 66), Color32::from_rgb(212, 215, 221);
    TEXT: Color32::from_rgb(230, 232, 236), Color32::from_rgb(26, 27, 30);
    MUTED: Color32::from_rgb(150, 155, 166), Color32::from_rgb(98, 103, 113);
    FIELD: Color32::from_rgb(18, 19, 21), Color32::from_rgb(255, 255, 255);
    /// Text on a tinted fill (ACCENT_BG(), SURFACE2(), RED_BG()): white on the
    /// dark ones, ordinary text on the light ones.
    ON_TINT: Color32::WHITE, Color32::from_rgb(26, 27, 30);
    /// A strong outline (selected, hovered) that stands out from the fill.
    STRONG: Color32::WHITE, Color32::from_rgb(26, 27, 30);
    /// Darkens a pane the keyboard isn't in.
    DIM: Color32::from_black_alpha(28), Color32::from_black_alpha(10);
}

/// Segoe Fluent Icons (Windows 11) / Segoe MDL2 Assets (Windows 10).
pub mod icon {
    pub const FOLDER: &str = "\u{E8B7}";
    pub const OPEN_FOLDER: &str = "\u{E838}";
    pub const FILE: &str = "\u{E7C3}";
    pub const DELETE: &str = "\u{E74D}";
    pub const ADD: &str = "\u{E710}";
    pub const NEW_WINDOW: &str = "\u{E78B}";
    pub const CLOSE: &str = "\u{E711}";
    pub const MINIMIZE: &str = "\u{E921}";
    pub const MAXIMIZE: &str = "\u{E922}";
    pub const RESTORE: &str = "\u{E923}";
    pub const WIN_CLOSE: &str = "\u{E8BB}";
    pub const CLOCK: &str = "\u{E823}";
    pub const CALENDAR: &str = "\u{E787}";
    pub const SETTINGS: &str = "\u{E713}";
    pub const REFRESH: &str = "\u{E72C}";
    pub const PLAY: &str = "\u{E768}";
    pub const SAVE: &str = "\u{E74E}";
    pub const SEARCH: &str = "\u{E721}";
    pub const WARNING: &str = "\u{E7BA}";
    pub const CHECK: &str = "\u{E73E}";
    pub const HOME: &str = "\u{E80F}";
    pub const HISTORY: &str = "\u{E81C}";
    pub const SYNC: &str = "\u{E895}";
    pub const COPY: &str = "\u{E8C8}";
    pub const BLOCK: &str = "\u{E733}";
    pub const VIDEO: &str = "\u{E714}";
    pub const MUSIC: &str = "\u{E8D6}";
    pub const PHOTO: &str = "\u{E91B}";
    pub const BOX: &str = "\u{E7B8}";
    pub const DISC: &str = "\u{E958}";
    pub const DRIVE: &str = "\u{EC59}";
    pub const BROOM: &str = "\u{EA99}";
    pub const LAYERS: &str = "\u{E81E}";
    pub const LIST: &str = "\u{E8FD}";
    pub const EDIT: &str = "\u{E70F}";
    pub const UNDO: &str = "\u{E7A7}";
    pub const BATTERY: &str = "\u{E83F}";
    pub const POWER: &str = "\u{E7E8}";
    pub const REPEAT: &str = "\u{E8EE}";
    pub const HAND: &str = "\u{E7C9}";
    pub const LIBRARY: &str = "\u{E8F1}";
    pub const CODE: &str = "\u{E943}";
    pub const SHIELD: &str = "\u{EA18}";
    pub const TAG: &str = "\u{E8EC}";
    pub const TIMER: &str = "\u{E916}";
    pub const EYE: &str = "\u{E7B3}";
    pub const FORWARD: &str = "\u{E72A}";
    pub const DOWN: &str = "\u{E74B}";
    pub const UP: &str = "\u{E74A}";
    pub const SLIDERS: &str = "\u{E9E9}";
    pub const ERROR: &str = "\u{EA39}";
    pub const DONE: &str = "\u{E930}";
    pub const TERMINAL: &str = "\u{E756}";
    pub const RULER: &str = "\u{ED5E}";
    pub const KEY: &str = "\u{E8D7}";
    pub const INFO: &str = "\u{E946}";
    pub const CHEVRON_RIGHT: &str = "\u{E76C}";
    pub const CHEVRON_DOWN: &str = "\u{E70D}";
    pub const CUT: &str = "\u{E8C6}";
    pub const PASTE: &str = "\u{E77F}";
    pub const RENAME: &str = "\u{E8AC}";
    pub const SORT: &str = "\u{E8CB}";
    pub const OPEN_WITH: &str = "\u{E7AC}";
    pub const MORE: &str = "\u{E712}";
    pub const LINK: &str = "\u{E71B}";
    pub const PIN: &str = "\u{E718}";
    pub const UNPIN: &str = "\u{E77A}";
    pub const UP_SMALL: &str = "\u{E70E}";
    pub const DOWN_SMALL: &str = "\u{E70D}";
    pub const BACK: &str = "\u{E72B}";
    pub const SPLIT: &str = "\u{E8A0}";
    pub const UNSPLIT: &str = "\u{E89F}";
    pub const CAMERA: &str = "\u{E722}";
    pub const GRIP: &str = "\u{E76F}";
    pub const COLOR: &str = "\u{E790}";
}

/// Text in the semibold face, for titles.
pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

/// Use Windows' fonts and our colours. Falls back to egui's own fonts for
/// any that can't be read.
pub fn install(ctx: &egui::Context) {
    let dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let read = |names: &[&str]| names.iter().find_map(|n| std::fs::read(dir.join(n)).ok());

    let mut fonts = FontDefinitions::default();
    let builtin = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let mut prop = Vec::new();
    let mut bold = Vec::new();
    if let Some(b) = read(&["segoeui.ttf"]) {
        fonts
            .font_data
            .insert("segoe".into(), Arc::new(FontData::from_owned(b)));
        prop.push("segoe".to_string());
    }
    if let Some(b) = read(&["seguisb.ttf", "segoeuib.ttf"]) {
        fonts
            .font_data
            .insert("segoe-sb".into(), Arc::new(FontData::from_owned(b)));
        bold.push("segoe-sb".to_string());
    }
    let mut icons = Vec::new();
    if let Some(b) = read(&["SegoeIcons.ttf", "segmdl2.ttf"]) {
        let tweak = egui::epaint::text::FontTweak {
            y_offset_factor: 0.12,
            ..Default::default()
        };
        fonts.font_data.insert(
            "icons".into(),
            Arc::new(FontData::from_owned(b).tweak(tweak)),
        );
        icons.push("icons".to_string());
    }
    prop.extend(builtin.iter().cloned());
    prop.extend(icons.iter().cloned());
    bold.extend(prop.iter().cloned());
    fonts.families.insert(FontFamily::Proportional, prop);
    fonts.families.insert(semibold(), bold);
    if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
        mono.extend(icons);
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::Theme::Dark);
    set_light(ctx, false);
}

/// Switch between the dark and light colours.
pub fn set_light(ctx: &egui::Context, light: bool) {
    LIGHT.store(light, Ordering::Relaxed);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        s.text_styles = [
            (TextStyle::Small, FontId::proportional(11.0)),
            (TextStyle::Body, FontId::proportional(13.0)),
            (TextStyle::Button, FontId::proportional(13.0)),
            (TextStyle::Heading, FontId::new(17.0, semibold())),
            (TextStyle::Monospace, FontId::monospace(12.0)),
        ]
        .into();
        let sp = &mut s.spacing;
        sp.item_spacing = Vec2::new(6.0, 5.0);
        sp.button_padding = Vec2::new(8.0, 3.0);
        sp.interact_size = Vec2::new(36.0, 22.0);
        sp.combo_width = 80.0;
        sp.icon_width = 16.0;
        sp.icon_width_inner = 10.0;

        let v = &mut s.visuals;
        v.dark_mode = !light;
        // Glyph edges: the dark curve thickens light text on a dark ground;
        // used for dark text on white it makes letters heavy and smudged, so
        // the light colours take the rasteriser's coverage as it is.
        v.text_options.color_transfer_function = if light {
            egui::epaint::FontColorTransferFunction::LIGHT_MODE_DEFAULT
        } else {
            egui::epaint::FontColorTransferFunction::DARK_MODE_DEFAULT
        };
        v.override_text_color = None;
        v.window_shadow = if light {
            egui::epaint::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(40) }
        } else {
            egui::Visuals::dark().window_shadow
        };
        v.popup_shadow = v.window_shadow;
        v.panel_fill = BG();
        v.window_fill = SURFACE();
        v.window_stroke = Stroke::new(1.0, BORDER());
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = FIELD();
        v.text_edit_bg_color = Some(FIELD());
        v.faint_bg_color = SURFACE();
        v.code_bg_color = SURFACE2();
        v.hyperlink_color = ACCENT();
        v.warn_fg_color = AMBER();
        v.error_fg_color = RED();
        v.selection.bg_fill = ACCENT_BG();
        v.selection.stroke = Stroke::new(1.0, ON_TINT());
        v.interact_cursor = Some(egui::CursorIcon::PointingHand);
        v.striped = false;
        let r = CornerRadius::same(6);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE();
        w.noninteractive.weak_bg_fill = SURFACE();
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER());
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT());
        w.noninteractive.corner_radius = r;
        for (wv, fill, stroke) in [
            (&mut w.inactive, SURFACE2(), Stroke::NONE),
            (&mut w.hovered, HOVER(), Stroke::new(1.0, if light { Color32::from_gray(170) } else { Color32::from_gray(90) })),
            (&mut w.active, if light { Color32::from_rgb(204, 209, 217) } else { Color32::from_rgb(66, 71, 80) }, Stroke::new(1.0, ACCENT())),
            (&mut w.open, HOVER(), Stroke::new(1.0, BORDER())),
        ] {
            wv.bg_fill = fill;
            wv.weak_bg_fill = fill;
            wv.bg_stroke = stroke;
            wv.corner_radius = r;
            wv.fg_stroke = Stroke::new(1.5, TEXT());
            wv.expansion = 0.0;
        }
    });
}

/// An icon and a word, as one button label.
pub fn label(icon: &str, text: &str) -> String {
    if text.is_empty() {
        icon.to_string()
    } else {
        format!("{icon}  {text}")
    }
}

/// A plain button with an icon.
pub fn button(ui: &mut egui::Ui, icon: &str, text: &str) -> Response {
    ui.add(egui::Button::new(label(icon, text)))
}

/// The main action: filled with the accent colour.
pub fn primary(ui: &mut egui::Ui, enabled: bool, icon: &str, text: &str) -> Response {
    let fill = if enabled { ACCENT() } else { SURFACE2() };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label(icon, text)).color(Color32::WHITE).strong())
            .fill(fill)
            .min_size(Vec2::new(0.0, 24.0)),
    )
}

/// A destructive action: red text, red fill when `strong`.
pub fn danger(ui: &mut egui::Ui, strong: bool, icon: &str, text: &str) -> Response {
    let b = egui::Button::new(RichText::new(label(icon, text)).color(if strong {
        Color32::WHITE
    } else {
        RED()
    }));
    ui.add(if strong { b.fill(RED()) } else { b })
}

/// A borderless icon button, for small actions inside rows.
pub fn icon_button(ui: &mut egui::Ui, icon: &str, hover: &str) -> Response {
    ui.add(egui::Button::new(RichText::new(icon).size(12.0)).frame_when_inactive(false))
        .on_hover_text(hover)
}

/// What [`reorder_rows`] drags: which list, and which row.
struct Reorder(egui::Id, usize);

/// Rows that can be put in another order: each starts with a handle to
/// drag it by, then `row` lays out the rest. A line shows where it will
/// go. Returns (from, to) when one is dropped in a new place.
pub fn reorder_rows(ui: &mut egui::Ui, salt: &str, n: usize, mut row: impl FnMut(&mut egui::Ui, usize)) -> Option<(usize, usize)> {
    let list = egui::Id::unique(salt);
    let dragging = egui::DragAndDrop::payload::<Reorder>(ui.ctx()).filter(|p| p.0 == list).map(|p| p.1);
    let pointer = ui.input(|i| i.pointer.latest_pos());
    let released = ui.input(|i| i.pointer.any_released());
    let mut out = None;
    for k in 0..n {
        let rect = ui
            .horizontal(|ui| {
                let (rect, h) = ui.allocate_exact_size(Vec2::new(18.0, 24.0), Sense::drag());
                let lit = h.hovered() || h.dragged();
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, icon::GRIP, FontId::proportional(13.0), if lit { TEXT() } else { MUTED() });
                if h.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                }
                h.dnd_set_drag_payload(Reorder(list, k));
                row(ui, k);
            })
            .response
            .rect;
        let Some(from) = dragging else { continue };
        let Some(p) = pointer else { continue };
        let band = rect.expand2(Vec2::new(0.0, ui.spacing().item_spacing.y / 2.0 + 0.5));
        if from == k || !band.y_range().contains(p.y) {
            continue;
        }
        let y = if from > k { band.top() } else { band.bottom() };
        ui.painter().hline(rect.x_range(), y, Stroke::new(2.0, ACCENT()));
        if released {
            out = Some((from, k));
        }
    }
    if out.is_some() {
        egui::DragAndDrop::clear_payload(ui.ctx());
    }
    out
}

/// A card: a rounded panel a little lighter than the background.
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    card_frame().show(ui, add).inner
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE())
        .stroke(Stroke::new(1.0, BORDER()))
        .corner_radius(10)
        .inner_margin(Margin::same(10))
}

/// A card's title: an accent icon and a semibold word.
pub fn title(ui: &mut egui::Ui, icon: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon).size(15.0).color(ACCENT()));
        ui.label(RichText::new(text).family(semibold()).size(14.5));
    });
    ui.add_space(2.0);
}

/// A big page title.
pub fn heading(ui: &mut egui::Ui, icon: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon).size(18.0).color(ACCENT()));
        ui.label(RichText::new(text).family(semibold()).size(18.0));
    });
}

/// A page's title row: icon and name on the left, `right` laid out from the
/// right edge (its first widget is the rightmost).
pub fn page_header(ui: &mut egui::Ui, icon: &str, text: &str, right: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.set_min_height(28.0);
        heading(ui, icon, text);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right);
    });
    ui.add_space(8.0);
}

/// A clickable card in a list, highlighted when `selected`.
pub fn select_card(
    ui: &mut egui::Ui,
    selected: bool,
    add: impl FnOnce(&mut egui::Ui),
) -> Response {
    let r = egui::Frame::new()
        .fill(if selected { ACCENT_BG() } else { SURFACE() })
        .stroke(Stroke::new(1.0, if selected { ACCENT() } else { BORDER() }))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            add(ui);
        })
        .response
        .interact(Sense::click());
    if r.hovered() && !selected {
        ui.painter()
            .rect_stroke(r.rect, 8, Stroke::new(1.0, MUTED()), egui::StrokeKind::Inside);
    }
    ui.add_space(4.0);
    r
}

/// Column header text for a hand-drawn table.
pub fn column_head(ui: &mut egui::Ui, width: f32, text: &str, right: bool) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::hover());
    let r = r.shrink2(Vec2::new(6.0, 0.0));
    let (at, align) = if right {
        (r.right_center(), egui::Align2::RIGHT_CENTER)
    } else {
        (r.left_center(), egui::Align2::LEFT_CENTER)
    };
    ui.painter().with_clip_rect(r).text(
        at,
        align,
        text,
        FontId::new(11.5, semibold()),
        MUTED(),
    );
}

/// Small grey text for a field's name.
pub fn caption(ui: &mut egui::Ui, text: &str) -> Response {
    ui.label(RichText::new(text).color(MUTED()).size(12.0))
}

/// A small rounded count or note.
pub fn badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) -> Response {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(9)
        .inner_margin(Margin::symmetric(7, 1))
        .show(ui, |ui| ui.label(RichText::new(text).size(11.0).color(fg)))
        .response
}

/// What happened to a chip this frame.
#[derive(Default)]
pub struct Chip {
    pub clicked: bool,
    pub removed: bool,
    pub response: Option<Response>,
}

/// A rounded pill. `on`: filled (in the list); off: outlined (can be added).
/// With `remove`, it has an × that reports `removed`. With `drag`, it can
/// also be picked up and dragged (the caller sets the payload).
///
/// Drawn as one widget, so a wrapping row moves it to the next line.
pub fn chip(
    ui: &mut egui::Ui,
    text: &str,
    on: bool,
    color: Color32,
    remove: bool,
    drag: bool,
) -> Chip {
    let font = FontId::proportional(14.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font.clone(), TEXT());
    let x_w = if remove { 20.0 } else { 0.0 };
    let size = Vec2::new(galley.size().x + 20.0 + x_w, 26.0);
    let sense = if drag {
        Sense::click_and_drag()
    } else {
        Sense::click()
    };
    let (rect, r) = ui.allocate_exact_size(size, sense);
    let x_rect = egui::Rect::from_min_max(
        egui::pos2(rect.right() - x_w - 4.0, rect.top()),
        rect.right_bottom(),
    );
    let over_x = remove
        && r.hover_pos().is_some_and(|p| x_rect.contains(p));
    let mut out = Chip::default();
    if r.clicked() {
        if over_x {
            out.removed = true;
        } else {
            out.clicked = true;
        }
    }
    if ui.is_rect_visible(rect) {
        paint_chip(ui.painter(), rect, text, on, color, remove, r.hovered(), over_x);
    }
    out.response = Some(if over_x {
        r.on_hover_text("Remove")
    } else {
        r
    });
    out
}

/// Draw a chip into `rect` (also used for the copy that follows the mouse
/// while one is dragged).
#[allow(clippy::too_many_arguments)]
pub fn paint_chip(
    p: &egui::Painter,
    rect: egui::Rect,
    text: &str,
    on: bool,
    color: Color32,
    remove: bool,
    hovered: bool,
    over_x: bool,
) {
    let (fill, stroke, fg) = if on {
        (color.gamma_multiply(0.28), Stroke::new(1.0, color), TEXT())
    } else {
        (Color32::TRANSPARENT, Stroke::new(1.0, BORDER()), MUTED())
    };
    let stroke = if hovered && !over_x {
        Stroke::new(1.0, if on { STRONG() } else { MUTED() })
    } else {
        stroke
    };
    p.rect(rect, 13, fill, stroke, egui::StrokeKind::Inside);
    p.text(
        rect.left_center() + Vec2::new(10.0, 0.0),
        egui::Align2::LEFT_CENTER,
        text,
        FontId::proportional(14.0),
        if hovered { TEXT() } else { fg },
    );
    if remove {
        let c = egui::pos2(rect.right() - 14.0, rect.center().y);
        if over_x {
            p.circle_filled(c, 9.0, HOVER());
        }
        p.text(
            c,
            egui::Align2::CENTER_CENTER,
            icon::CLOSE,
            FontId::proportional(10.0),
            if over_x { ON_TINT() } else { MUTED() },
        );
    }
}

/// An on/off switch.
pub fn switch(ui: &mut egui::Ui, on: &mut bool) -> Response {
    let size = Vec2::new(40.0, 22.0);
    let (rect, mut r) = ui.allocate_exact_size(size, Sense::click());
    if r.clicked() {
        *on = !*on;
        r.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(r.id, *on);
        let fill = if *on {
            ACCENT()
        } else if r.hovered() {
            HOVER()
        } else {
            SURFACE2()
        };
        let p = ui.painter();
        p.rect(
            rect,
            11,
            fill,
            Stroke::new(1.0, if *on { ACCENT() } else if is_light() { Color32::from_gray(165) } else { Color32::from_gray(95) }),
            egui::StrokeKind::Inside,
        );
        let x = egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, t);
        p.circle_filled(
            egui::pos2(x, rect.center().y),
            7.0,
            if *on { Color32::WHITE } else { MUTED() },
        );
    }
    r
}

/// A switch with its words beside it; clicking the words flips it too.
pub fn switch_row(ui: &mut egui::Ui, on: &mut bool, icon: &str, text: &str) -> Response {
    ui.horizontal(|ui| {
        let mut r = switch(ui, on);
        let l = ui.add(
            egui::Label::new(label(icon, text))
                .sense(Sense::click())
                .selectable(false),
        );
        if l.clicked() {
            *on = !*on;
            r.mark_changed();
        }
        r
    })
    .inner
}

/// One choice out of a few, as a row of joined buttons.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    value: &mut T,
    items: &[(T, &str, &str)],
) -> bool {
    let mut changed = false;
    egui::Frame::new()
        .fill(FIELD())
        .corner_radius(8)
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.horizontal(|ui| {
                for &(v, ic, text) in items {
                    let sel = *value == v;
                    let b = egui::Button::new(
                        RichText::new(label(ic, text)).color(if sel { Color32::WHITE } else { MUTED() }),
                    )
                    .fill(if sel { ACCENT() } else { Color32::TRANSPARENT })
                    .frame_when_inactive(sel)
                    .min_size(Vec2::new(0.0, 24.0));
                    if ui.add(b).clicked() && !sel {
                        *value = v;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// Seven day buttons, Monday first. Returns true when changed.
pub fn days(ui: &mut egui::Ui, days: &mut Vec<u8>) -> bool {
    const SHORT: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (i, name) in SHORT.iter().enumerate() {
            let d = i as u8;
            let on = days.contains(&d);
            let b = egui::Button::new(
                RichText::new(*name)
                    .color(if on { Color32::WHITE } else { MUTED() })
                    .strong(),
            )
            .fill(if on { ACCENT() } else { SURFACE2() })
            .corner_radius(16)
            .min_size(Vec2::new(36.0, 32.0));
            if ui.add(b).clicked() {
                if on {
                    days.retain(|x| *x != d);
                } else {
                    days.push(d);
                    days.sort();
                }
                changed = true;
            }
        }
        ui.add_space(8.0);
        for (text, set) in [
            ("Every day", &[0u8, 1, 2, 3, 4, 5, 6][..]),
            ("Weekdays", &[0, 1, 2, 3, 4][..]),
            ("Weekends", &[5, 6][..]),
        ] {
            let sel = days.as_slice() == set;
            if ui
                .add(egui::Button::new(RichText::new(text).size(12.0)).selected(sel))
                .clicked()
            {
                *days = set.to_vec();
                changed = true;
            }
        }
    });
    changed
}

/// Hour and minute drop-downs for a time of day (minutes after midnight).
pub fn time(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, minute: &mut u32) -> bool {
    let id = egui::Id::unique(id);
    let (mut h, mut m) = (*minute / 60, *minute % 60);
    let mut changed = false;
    egui::Frame::new()
        .fill(FIELD())
        .corner_radius(6)
        .inner_margin(Margin::symmetric(4, 2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::CLOCK).color(MUTED()));
                egui::ComboBox::from_id_salt(id.with("h"))
                    .selected_text(RichText::new(format!("{h:02}")).monospace().size(13.5))
                    .width(52.0)
                    .height(320.0)
                    .show_ui(ui, |ui| {
                        for x in 0..24 {
                            changed |= ui
                                .selectable_value(&mut h, x, format!("{x:02}"))
                                .changed();
                        }
                    });
                ui.label(RichText::new(":").strong());
                egui::ComboBox::from_id_salt(id.with("m"))
                    .selected_text(RichText::new(format!("{m:02}")).monospace().size(13.5))
                    .width(52.0)
                    .height(320.0)
                    .show_ui(ui, |ui| {
                        let mut opts: Vec<u32> = (0..60).step_by(5).collect();
                        if !opts.contains(&m) {
                            opts.push(m);
                            opts.sort();
                        }
                        for x in opts {
                            changed |= ui
                                .selectable_value(&mut m, x, format!("{x:02}"))
                                .changed();
                        }
                    });
            });
        });
    if changed {
        *minute = h * 60 + m;
    }
    changed
}

/// A filled circle, for status colours.
pub fn dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (r, _) = ui.allocate_exact_size(
        egui::vec2(radius * 2.0 + 4.0, radius * 2.0),
        egui::Sense::hover(),
    );
    ui.painter().circle_filled(r.center(), radius, color);
}

/// A thin horizontal bar, `frac` filled.
pub fn bar(ui: &mut egui::Ui, width: f32, frac: f32, color: Color32) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(width, 8.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 4, SURFACE2());
    let mut f = r;
    f.set_width((r.width() * frac.clamp(0.0, 1.0)).max(if frac > 0.0 { 3.0 } else { 0.0 }));
    p.rect_filled(f, 4, color);
}

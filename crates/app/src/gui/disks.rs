//! The Disks page (recovery window): every disk with its partition table,
//! a map of it, and the changes Disk Management makes: initialize as GPT or
//! MBR, clean, create, format, delete, drive letters, active, extend,
//! shrink. Each change runs through diskpart ([`btu_jobs::diskmgmt`]);
//! the ones that erase anything take a second click.

use btu_jobs::diskmgmt::{self, DiskView, NewKind, NewPartition, PartView, Table};
use btu_scan::human_bytes;
use egui::{self, Color32, RichText, Sense, Stroke};

use super::style::{self, AMBER, MUTED, icon};
use super::{App, Done};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sel {
    Part(u32),
    /// A free stretch, by its offset.
    Free(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Mib,
    Gib,
}

/// A change waiting for its second click.
#[derive(Clone, Debug, PartialEq)]
enum Op {
    Init(u32, Table),
    Clean(u32),
    Online(u32),
    Format { disk: u32, part: u32, fs: String, label: String, quick: bool },
    Delete(u32, u32),
    Assign(u32, u32, Option<char>),
    Unassign(u32, u32),
    Active(u32, u32),
    Extend(u32, u32),
    Shrink(u32, u32, u64),
    Create(NewPartitionOp),
    Rescan,
}

#[derive(Clone, Debug, PartialEq)]
struct NewPartitionOp {
    disk: u32,
    offset: u64,
    size: u64,
    kind: Kind,
    fs: Option<String>,
    label: String,
    letter: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Data,
    Efi,
    Msr,
    Recovery,
}

impl Kind {
    fn text(self) -> &'static str {
        match self {
            Kind::Data => "Basic data",
            Kind::Efi => "EFI System",
            Kind::Msr => "MS Reserved",
            Kind::Recovery => "Recovery",
        }
    }

    fn new_kind(self) -> NewKind {
        match self {
            Kind::Data => NewKind::Data,
            Kind::Efi => NewKind::Efi,
            Kind::Msr => NewKind::Msr,
            Kind::Recovery => NewKind::Recovery,
        }
    }

    /// The size it is usually made.
    fn usual(self) -> Option<u64> {
        match self {
            Kind::Data => None,
            Kind::Efi => Some(260 * MIB),
            Kind::Msr => Some(16 * MIB),
            Kind::Recovery => Some(1024 * MIB),
        }
    }
}

impl Op {
    fn title(&self) -> String {
        match self {
            Op::Init(d, t) => format!("Initializing disk {d} as {}", if *t == Table::Gpt { "GPT" } else { "MBR" }),
            Op::Clean(d) => format!("Cleaning disk {d}"),
            Op::Online(d) => format!("Bringing disk {d} online"),
            Op::Format { disk, part, fs, .. } => format!("Formatting disk {disk} partition {part} {fs}"),
            Op::Delete(d, p) => format!("Deleting disk {d} partition {p}"),
            Op::Assign(d, p, _) => format!("Lettering disk {d} partition {p}"),
            Op::Unassign(d, p) => format!("Removing the letter of disk {d} partition {p}"),
            Op::Active(d, p) => format!("Marking disk {d} partition {p} active"),
            Op::Extend(d, p) => format!("Extending disk {d} partition {p}"),
            Op::Shrink(d, p, _) => format!("Shrinking disk {d} partition {p}"),
            Op::Create(c) => format!("Creating a partition on disk {}", c.disk),
            Op::Rescan => "Rescanning disks".into(),
        }
    }

    fn run(self) -> Result<String, String> {
        match self {
            Op::Init(d, t) => diskmgmt::initialize(d, t),
            Op::Clean(d) => diskmgmt::clean(d),
            Op::Online(d) => diskmgmt::online(d),
            Op::Format { disk, part, fs, label, quick } => diskmgmt::format(disk, part, &fs, &label, quick),
            Op::Delete(d, p) => diskmgmt::delete(d, p),
            Op::Assign(d, p, l) => diskmgmt::assign(d, p, l),
            Op::Unassign(d, p) => diskmgmt::unassign(d, p),
            Op::Active(d, p) => diskmgmt::set_active(d, p),
            Op::Extend(d, p) => diskmgmt::extend(d, p, None),
            Op::Shrink(d, p, by) => diskmgmt::shrink(d, p, by),
            Op::Create(c) => diskmgmt::create(&NewPartition {
                disk: c.disk,
                offset: c.offset,
                size: c.size,
                kind: c.kind.new_kind(),
                filesystem: c.fs,
                label: c.label,
                letter: c.letter,
            }),
            Op::Rescan => diskmgmt::rescan(),
        }
    }
}

pub struct View {
    list: Vec<DiskView>,
    loaded: bool,
    sel: Option<(u32, Sel)>,
    /// The erasing change shown as "Confirm: ...".
    armed: Option<Op>,
    fs: usize,
    label: String,
    quick: bool,
    letter: Option<char>,
    kind: Kind,
    size: String,
    unit: Unit,
    new_letter: bool,
    shrink: String,
    /// Drive letters in use.
    used: Vec<char>,
}

impl Default for View {
    fn default() -> View {
        View {
            list: Vec::new(),
            loaded: false,
            sel: None,
            armed: None,
            fs: 0,
            label: String::new(),
            quick: true,
            letter: None,
            kind: Kind::Data,
            size: String::new(),
            unit: Unit::Gib,
            new_letter: true,
            shrink: String::new(),
            used: Vec::new(),
        }
    }
}

impl View {
    pub fn set(&mut self, list: Vec<DiskView>) {
        self.list = list;
        self.loaded = true;
        self.armed = None;
        self.used = btu_scan::drives::list().iter().filter_map(|d| d.root.chars().next()).collect();
        // Keep the selection while it still exists.
        if let Some((d, s)) = self.sel {
            let still = self.list.iter().find(|x| x.number == d).is_some_and(|disk| match s {
                Sel::Part(n) => disk.parts.iter().any(|p| p.entry.number == n),
                Sel::Free(o) => disk.free.iter().any(|f| f.0 == o),
            });
            if !still {
                self.sel = None;
            }
        }
    }

    fn pick(&mut self, disk: u32, s: Sel, d: &DiskView) {
        if self.sel == Some((disk, s)) {
            return;
        }
        self.sel = Some((disk, s));
        self.armed = None;
        self.letter = None;
        self.shrink.clear();
        match s {
            Sel::Part(n) => {
                let p = d.parts.iter().find(|p| p.entry.number == n);
                self.label = p.map(|p| p.label.clone()).unwrap_or_default();
                self.fs = p
                    .and_then(|p| diskmgmt::FILESYSTEMS.iter().position(|f| f.eq_ignore_ascii_case(&p.filesystem)))
                    .unwrap_or(0);
            }
            Sel::Free(o) => {
                self.kind = Kind::Data;
                self.label.clear();
                self.fs = 0;
                let len = d.free.iter().find(|f| f.0 == o).map_or(0, |f| f.1);
                self.set_size(len);
            }
        }
    }

    fn set_size(&mut self, bytes: u64) {
        if bytes >= GIB {
            self.unit = Unit::Gib;
            self.size = trim_num(bytes as f64 / GIB as f64);
        } else {
            self.unit = Unit::Mib;
            self.size = (bytes / MIB).to_string();
        }
    }

    fn size_bytes(&self) -> Option<u64> {
        let v: f64 = self.size.trim().replace(',', ".").parse().ok()?;
        if v <= 0.0 {
            return None;
        }
        let m = match self.unit {
            Unit::Mib => MIB,
            Unit::Gib => GIB,
        } as f64;
        Some(((v * m) as u64) / MIB * MIB)
    }
}

fn trim_num(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Read the disks now (opening the page).
pub fn load(app: &mut App, _ctx: &egui::Context) {
    app.disks.set(diskmgmt::list());
}

fn start(app: &mut App, ctx: &egui::Context, op: Op) {
    app.disks.armed = None;
    let title = op.title();
    app.spawn(ctx, title, None, move |_, _| {
        let r = op.run();
        Done::Disks(Some(r), diskmgmt::list())
    });
}

/// A partition's colour on the map.
fn colour(p: &PartView) -> Color32 {
    if p.entry.container {
        return style::SURFACE2();
    }
    match p.kind.as_str() {
        "EFI System" => Color32::from_rgb(150, 110, 220),
        "MS Reserved" => Color32::from_rgb(110, 116, 128),
        "Recovery" | "System Reserved" => Color32::from_rgb(196, 140, 52),
        "Basic data" | "Data" | "NTFS/exFAT" | "FAT" | "FAT32" => style::ACCENT(),
        _ => Color32::from_rgb(60, 160, 150),
    }
}

fn short_id(id: &str) -> String {
    if let Some(sig) = id.strip_prefix("mbr-") {
        return sig.to_uppercase();
    }
    id.trim_matches(['{', '}']).to_uppercase()
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    if !app.disks.loaded {
        load(app, ctx);
    }
    let busy = app.busy();
    let mut op: Option<Op> = None;
    let mut refresh = false;
    style::page_header(ui, icon::LAYERS, "Disks", |ui| {
        if style::icon_button(ui, icon::REFRESH, "Refresh").clicked() {
            refresh = true;
        }
        if ui.add_enabled(!busy, egui::Button::new(style::label(icon::SEARCH, "Rescan"))).clicked() {
            op = Some(Op::Rescan);
        }
    });
    if refresh {
        load(app, ctx);
    }
    let list = app.disks.list.clone();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for d in &list {
                style::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    disk_card(&mut app.disks, ui, d, busy, &mut op);
                });
                ui.add_space(10.0);
            }
        });
    if let Some(o) = op {
        start(app, ctx, o);
    }
}

/// A button for an erasing change: the first click arms it, the second
/// (on "Confirm: ...") runs it.
fn erasing(v: &mut View, ui: &mut egui::Ui, enabled: bool, ic: &str, text: &str, this: Op, out: &mut Option<Op>) {
    let armed = v.armed.as_ref() == Some(&this);
    let label = if armed { format!("Confirm: {text}") } else { text.to_string() };
    let r = ui.add_enabled_ui(enabled, |ui| style::danger(ui, armed, ic, &label)).inner;
    if r.clicked() {
        if armed {
            *out = Some(this);
        } else {
            v.armed = Some(this);
        }
    }
}

fn disk_card(v: &mut View, ui: &mut egui::Ui, d: &DiskView, busy: bool, op: &mut Option<Op>) {
    let l = &d.layout;
    let n = d.number;
    let can = !busy && !d.system;
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon::DRIVE).size(15.0).color(style::ACCENT()));
        ui.label(RichText::new(format!("Disk {n}")).family(style::semibold()).size(14.5));
        let mut words = vec![];
        if !d.model.is_empty() {
            words.push(d.model.clone());
        }
        words.push(human_bytes(l.size));
        words.push(l.style.clone());
        if !d.bus.is_empty() {
            words.push(d.bus.clone());
        }
        if l.sector_size != 0 && l.sector_size != 512 {
            words.push(format!("{} B sectors", l.sector_size));
        }
        let r = ui.label(RichText::new(words.join(" · ")).color(MUTED()));
        if !l.id.is_empty() {
            r.on_hover_text(short_id(&l.id));
        }
        if d.system {
            style::badge(ui, "Windows", style::ON_TINT(), style::SURFACE2());
        }
        if l.offline {
            style::badge(ui, "Offline", Color32::BLACK, AMBER());
        }
        if !l.writable {
            style::badge(ui, "Read-only", Color32::BLACK, AMBER());
        }
        if d.removable {
            style::badge(ui, "Removable", style::ON_TINT(), style::SURFACE2());
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            erasing(v, ui, can, icon::BROOM, "Clean", Op::Clean(n), op);
            erasing(v, ui, can, icon::LAYERS, "Initialize MBR", Op::Init(n, Table::Mbr), op);
            erasing(v, ui, can, icon::LAYERS, "Initialize GPT", Op::Init(n, Table::Gpt), op);
            if (l.offline || !l.writable) && ui.add_enabled(!busy, egui::Button::new(style::label(icon::CHECK, "Online"))).clicked() {
                *op = Some(Op::Online(n));
            }
            if v.armed.as_ref().is_some_and(|a| matches!(a, Op::Clean(x) | Op::Init(x, _) if *x == n))
                && style::button(ui, icon::CLOSE, "Cancel").clicked()
            {
                v.armed = None;
            }
        });
    });
    ui.add_space(6.0);
    map(v, ui, d);
    ui.add_space(6.0);
    table(v, ui, d);
    if let Some((sd, s)) = v.sel
        && sd == n
    {
        ui.add_space(6.0);
        ui.separator();
        match s {
            Sel::Part(p) => {
                if let Some(pv) = d.parts.iter().find(|x| x.entry.number == p) {
                    part_actions(v, ui, d, pv, can, op);
                }
            }
            Sel::Free(o) => {
                if let Some(&(off, len)) = d.free.iter().find(|f| f.0 == o) {
                    free_actions(v, ui, d, off, len, can, op);
                }
            }
        }
    }
}

/// The disk as a bar: partitions and free space in proportion (with a
/// minimum width so small ones stay clickable).
fn map(v: &mut View, ui: &mut egui::Ui, d: &DiskView) {
    let size = d.layout.size.max(1) as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), Sense::hover());
    let mut items: Vec<(u64, u64, Sel)> = d
        .parts
        .iter()
        .filter(|p| !p.entry.container)
        .map(|p| (p.entry.offset, p.entry.length, Sel::Part(p.entry.number)))
        .chain(d.free.iter().map(|&(o, l)| (o, l, Sel::Free(o))))
        .collect();
    items.sort_by_key(|i| i.0);
    if items.is_empty() {
        ui.painter().rect_filled(rect, 6, style::FIELD());
        return;
    }
    // Widths: proportional, but at least 36 px each, scaled to fit.
    let min = 36.0f32;
    let raw: Vec<f32> = items.iter().map(|i| (i.1 as f32 / size * rect.width()).max(min)).collect();
    let total: f32 = raw.iter().sum();
    let scale = rect.width() / total;
    let mut x = rect.left();
    for (i, (_, len, s)) in items.iter().enumerate() {
        let w = raw[i] * scale;
        let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w - 2.0, rect.height()));
        x += w;
        let resp = ui.interact(r, ui.scope_id().with(("dmap", d.number, i)), Sense::click());
        let selected = v.sel == Some((d.number, *s));
        let (fill, text) = match s {
            Sel::Part(n) => {
                let p = d.parts.iter().find(|p| p.entry.number == *n);
                let name = p.map(|p| if p.letter.is_empty() { p.kind.clone() } else { p.letter.trim_end_matches('\\').to_string() }).unwrap_or_default();
                (p.map(colour).unwrap_or(style::ACCENT()), format!("{name}  {}", human_bytes(*len)))
            }
            Sel::Free(_) => (style::FIELD(), human_bytes(*len)),
        };
        let p = ui.painter();
        p.rect_filled(r, 5, if resp.hovered() { fill.gamma_multiply(1.15) } else { fill });
        if selected || matches!(s, Sel::Free(_)) {
            let stroke = if selected { Stroke::new(2.0, style::STRONG()) } else { Stroke::new(1.0, style::BORDER()) };
            p.rect_stroke(r, 5, stroke, egui::StrokeKind::Inside);
        }
        let galley = p.layout_no_wrap(text, egui::FontId::proportional(12.0), Color32::WHITE);
        if galley.size().x + 8.0 < r.width() {
            p.galley(r.center() - galley.size() / 2.0, galley, Color32::WHITE);
        }
        if resp.clicked() {
            v.pick(d.number, *s, d);
        }
    }
}

fn table(v: &mut View, ui: &mut egui::Ui, d: &DiskView) {
    let mut rows: Vec<(u64, Sel)> = d.parts.iter().map(|p| (p.entry.offset, Sel::Part(p.entry.number))).collect();
    rows.extend(d.free.iter().map(|&(o, _)| (o, Sel::Free(o))));
    rows.sort_by_key(|r| (r.0, matches!(r.1, Sel::Free(_))));
    if rows.is_empty() {
        return;
    }
    egui::Grid::new(("dtable", d.number))
        .num_columns(8)
        .spacing([22.0, 4.0])
        .striped(true)
        .show(ui, |ui| {
            for h in ["#", "Type", "Drive", "Label", "File system", "Start", "Size", "Used"] {
                ui.label(RichText::new(h).color(MUTED()));
            }
            ui.end_row();
            for (_, s) in rows {
                let selected = v.sel == Some((d.number, s));
                match s {
                    Sel::Part(n) => {
                        let Some(p) = d.parts.iter().find(|p| p.entry.number == n) else { continue };
                        let num = if p.entry.container { "Ext".to_string() } else { n.to_string() };
                        if ui.selectable_label(selected, RichText::new(num).family(style::semibold())).clicked() && !p.entry.container {
                            v.pick(d.number, s, d);
                        }
                        let mut kind = p.kind.clone();
                        if p.active {
                            kind.push_str(" · Active");
                        }
                        ui.label(kind);
                        ui.label(RichText::new(p.letter.trim_end_matches('\\')).family(style::semibold()));
                        ui.label(&p.label);
                        ui.label(&p.filesystem);
                        ui.label(human_bytes(p.entry.offset));
                        ui.label(human_bytes(p.entry.length));
                        match (p.total, p.free) {
                            (Some(t), Some(f)) => ui.label(human_bytes(t.saturating_sub(f))),
                            _ => ui.label(""),
                        };
                    }
                    Sel::Free(o) => {
                        let len = d.free.iter().find(|f| f.0 == o).map_or(0, |f| f.1);
                        if ui.selectable_label(selected, RichText::new(icon::ADD).size(11.0)).clicked() {
                            v.pick(d.number, s, d);
                        }
                        ui.label(RichText::new("Unallocated").color(MUTED()));
                        for _ in 0..3 {
                            ui.label("");
                        }
                        ui.label(RichText::new(human_bytes(o)).color(MUTED()));
                        ui.label(RichText::new(human_bytes(len)).color(MUTED()));
                        ui.label("");
                    }
                }
                ui.end_row();
            }
        });
}

fn fs_combo(v: &mut View, ui: &mut egui::Ui, id: &str) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(diskmgmt::FILESYSTEMS[v.fs])
        .width(80.0)
        .show_ui(ui, |ui| {
            for (i, f) in diskmgmt::FILESYSTEMS.iter().enumerate() {
                ui.selectable_value(&mut v.fs, i, *f);
            }
        });
}

fn part_actions(v: &mut View, ui: &mut egui::Ui, d: &DiskView, p: &PartView, can: bool, op: &mut Option<Op>) {
    let (n, pn) = (d.number, p.entry.number);
    ui.horizontal(|ui| {
        ui.label(RichText::new(diskmgmt::part_name(n, p)).family(style::semibold()));
        if !p.entry.id.is_empty() {
            ui.label(RichText::new(short_id(&p.entry.id)).color(MUTED()).size(11.0).monospace());
        }
        ui.label(RichText::new(&p.entry.kind).color(MUTED()).size(11.0).monospace());
    });
    ui.add_space(4.0);
    // No file system goes on an MS Reserved partition.
    let volume = p.kind != "MS Reserved";
    egui::Grid::new(("pact", n, pn)).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        if !volume {
            return;
        }
        ui.label("Format");
        ui.horizontal(|ui| {
            fs_combo(v, ui, "pfs");
            ui.label("Label");
            ui.add(egui::TextEdit::singleline(&mut v.label).desired_width(160.0).char_limit(32));
            ui.checkbox(&mut v.quick, "Quick");
            let this = Op::Format {
                disk: n,
                part: pn,
                fs: diskmgmt::FILESYSTEMS[v.fs].to_string(),
                label: v.label.trim().to_string(),
                quick: v.quick,
            };
            // Changing a field disarms: the confirm is for what is shown.
            if matches!(v.armed, Some(Op::Format { .. })) && v.armed.as_ref() != Some(&this) {
                v.armed = None;
            }
            erasing(v, ui, can, icon::EDIT, "Format", this, op);
        });
        ui.end_row();

        ui.label("Drive letter");
        ui.horizontal(|ui| {
            let free: Vec<char> = ('C'..='Z').filter(|c| !v.used.contains(c)).collect();
            egui::ComboBox::from_id_salt("pletter")
                .selected_text(v.letter.map_or("Next free".to_string(), |c| format!("{c}:")))
                .width(90.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut v.letter, None, "Next free");
                    for c in free {
                        ui.selectable_value(&mut v.letter, Some(c), format!("{c}:"));
                    }
                });
            if ui.add_enabled(can, egui::Button::new(style::label(icon::TAG, "Assign"))).clicked() {
                *op = Some(Op::Assign(n, pn, v.letter));
            }
            if !p.letter.is_empty() && ui.add_enabled(can, egui::Button::new(style::label(icon::CLOSE, "Remove letter"))).clicked() {
                *op = Some(Op::Unassign(n, pn));
            }
        });
        ui.end_row();

        let after = diskmgmt::free_after(d, p.entry.offset, p.entry.length);
        ui.label("Size");
        ui.horizontal(|ui| {
            if after > 0 && ui.add_enabled(can, egui::Button::new(style::label(icon::ADD, &format!("Extend +{}", human_bytes(after))))).clicked() {
                *op = Some(Op::Extend(n, pn));
            }
            ui.add(egui::TextEdit::singleline(&mut v.shrink).desired_width(70.0));
            ui.label("MiB");
            let by = v.shrink.trim().parse::<u64>().ok().filter(|m| *m > 0 && m * MIB < p.entry.length).map(|m| m * MIB);
            if ui.add_enabled(can && by.is_some(), egui::Button::new(style::label(icon::RULER, "Shrink"))).clicked()
                && let Some(by) = by
            {
                *op = Some(Op::Shrink(n, pn, by));
            }
        });
        ui.end_row();
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        erasing(v, ui, can, icon::DELETE, "Delete partition", Op::Delete(n, pn), op);
        if d.layout.style == "MBR" && !p.active && ui.add_enabled(can, egui::Button::new(style::label(icon::CHECK, "Set active"))).clicked() {
            *op = Some(Op::Active(n, pn));
        }
        if v.armed.as_ref().is_some_and(|a| matches!(a, Op::Delete(..) | Op::Format { .. })) && style::button(ui, icon::CLOSE, "Cancel").clicked() {
            v.armed = None;
        }
    });
}

fn free_actions(v: &mut View, ui: &mut egui::Ui, d: &DiskView, off: u64, len: u64, can: bool, op: &mut Option<Op>) {
    let gpt = d.layout.style == "GPT";
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("Disk {} · Unallocated", d.number)).family(style::semibold()));
        ui.label(RichText::new(format!("{} at {}", human_bytes(len), human_bytes(off))).color(MUTED()));
    });
    ui.add_space(4.0);
    egui::Grid::new(("fact", d.number, off)).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("Type");
        let before = v.kind;
        egui::ComboBox::from_id_salt("nkind").selected_text(v.kind.text()).width(130.0).show_ui(ui, |ui| {
            for k in [Kind::Data, Kind::Efi, Kind::Msr, Kind::Recovery] {
                if k == Kind::Msr && !gpt {
                    continue;
                }
                ui.selectable_value(&mut v.kind, k, k.text());
            }
        });
        if v.kind != before {
            let s = v.kind.usual().map_or(len, |u| u.min(len));
            v.set_size(s);
            v.fs = match v.kind {
                Kind::Efi => 1,
                _ => 0,
            };
        }
        ui.end_row();

        ui.label("Size");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut v.size).desired_width(70.0));
            egui::ComboBox::from_id_salt("nunit")
                .selected_text(if v.unit == Unit::Gib { "GiB" } else { "MiB" })
                .width(56.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut v.unit, Unit::Mib, "MiB");
                    ui.selectable_value(&mut v.unit, Unit::Gib, "GiB");
                });
            if ui.button(format!("All {}", human_bytes(len))).clicked() {
                v.set_size(len);
            }
        });
        ui.end_row();

        let has_fs = matches!(v.kind, Kind::Data | Kind::Recovery);
        if has_fs {
            ui.label("File system");
            ui.horizontal(|ui| {
                fs_combo(v, ui, "nfs");
                ui.label("Label");
                ui.add(egui::TextEdit::singleline(&mut v.label).desired_width(160.0).char_limit(32));
                if v.kind == Kind::Data {
                    ui.checkbox(&mut v.new_letter, "Drive letter");
                }
            });
            ui.end_row();
        } else if v.kind == Kind::Efi {
            ui.label("File system");
            ui.label("FAT32");
            ui.end_row();
        }
    });
    ui.add_space(4.0);
    // Up to the free stretch: a size typed a hair over (rounding) fits.
    let size = v.size_bytes().map(|s| if s > len && s - len < 16 * MIB { len } else { s });
    let ok = can && size.is_some_and(|s| s >= MIB && s <= len);
    let text = format!("Create {}", size.filter(|_| ok).map(human_bytes).unwrap_or_default());
    if style::primary(ui, ok, icon::ADD, text.trim()).clicked()
        && let Some(size) = size
    {
        let has_fs = matches!(v.kind, Kind::Data | Kind::Recovery);
        *op = Some(Op::Create(NewPartitionOp {
            disk: d.number,
            offset: off,
            size,
            kind: v.kind,
            fs: has_fs.then(|| diskmgmt::FILESYSTEMS[v.fs].to_string()),
            label: v.label.trim().to_string(),
            letter: v.new_letter && v.kind == Kind::Data,
        }));
    }
}

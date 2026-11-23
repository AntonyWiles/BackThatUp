//! When a job runs, picked with buttons and drop-downs: how often, which
//! days, what times. The coming week is drawn underneath so the result can
//! be seen at a glance.

use btu_core::time::Local;
use btu_jobs::schedule::{Schedule, Window};
use egui::{self, Color32, RichText, Sense, Stroke, Vec2};

use super::style::{self, ACCENT, BORDER, FIELD, MUTED, SURFACE2, icon};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Manual,
    Repeat,
    Weekly,
    Monthly,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unit {
    Minutes,
    Hours,
}

const ALL_DAYS: [u8; 7] = [0, 1, 2, 3, 4, 5, 6];

/// A schedule being edited. Every mode keeps its own settings, so flipping
/// between modes doesn't lose what was set in another.
#[derive(Clone, Debug)]
pub struct Edit {
    pub mode: Mode,
    every: u32,
    unit: Unit,
    repeat_days: Vec<u8>,
    window_on: bool,
    from: u32,
    until: u32,
    days: Vec<u8>,
    times: Vec<u32>,
    month_days: Vec<u8>,
}

impl Default for Edit {
    fn default() -> Edit {
        Edit {
            mode: Mode::Weekly,
            every: 1,
            unit: Unit::Hours,
            repeat_days: ALL_DAYS.to_vec(),
            window_on: false,
            from: 8 * 60,
            until: 18 * 60,
            days: ALL_DAYS.to_vec(),
            times: vec![2 * 60],
            month_days: vec![1],
        }
    }
}

impl Edit {
    pub fn new(s: &Schedule) -> Edit {
        let mut e = Edit::default();
        match s {
            Schedule::Manual => e.mode = Mode::Manual,
            Schedule::Every {
                minutes,
                days,
                window,
            } => {
                e.mode = Mode::Repeat;
                if minutes % 60 == 0 {
                    (e.every, e.unit) = (minutes / 60, Unit::Hours);
                } else {
                    (e.every, e.unit) = (*minutes, Unit::Minutes);
                }
                if !days.is_empty() {
                    e.repeat_days = days.clone();
                }
                if let Some(w) = window {
                    e.window_on = true;
                    (e.from, e.until) = (w.from, w.until);
                }
            }
            Schedule::Daily { times } => {
                e.mode = Mode::Weekly;
                e.times = times.clone();
            }
            Schedule::Weekly { days, times } => {
                e.mode = Mode::Weekly;
                e.days = days.clone();
                e.times = times.clone();
            }
            Schedule::Monthly { days, times } => {
                e.mode = Mode::Monthly;
                e.month_days = days.clone();
                e.times = times.clone();
            }
        }
        if e.times.is_empty() {
            e.times.push(2 * 60);
        }
        e
    }

    /// The schedule as set, or what is missing.
    pub fn build(&self) -> Result<Schedule, String> {
        let mut times = self.times.clone();
        times.sort();
        times.dedup();
        Ok(match self.mode {
            Mode::Manual => Schedule::Manual,
            Mode::Repeat => {
                if self.every == 0 {
                    return Err("Schedule: repeat every 1 minute or more".into());
                }
                if self.repeat_days.is_empty() {
                    return Err("Schedule: pick at least one day".into());
                }
                Schedule::Every {
                    minutes: match self.unit {
                        Unit::Minutes => self.every,
                        Unit::Hours => self.every * 60,
                    },
                    days: if self.repeat_days.len() == 7 {
                        Vec::new()
                    } else {
                        self.repeat_days.clone()
                    },
                    window: self.window_on.then_some(Window {
                        from: self.from,
                        until: self.until,
                    }),
                }
            }
            Mode::Weekly => {
                if self.days.is_empty() {
                    return Err("Schedule: pick at least one day".into());
                }
                if self.days.len() == 7 {
                    Schedule::Daily { times }
                } else {
                    Schedule::Weekly {
                        days: self.days.clone(),
                        times,
                    }
                }
            }
            Mode::Monthly => {
                if self.month_days.is_empty() {
                    return Err("Schedule: pick at least one day of the month".into());
                }
                let mut days = self.month_days.clone();
                days.sort();
                Schedule::Monthly { days, times }
            }
        })
    }
}

/// The settings beside the schedule itself.
pub struct Extras<'a> {
    pub watch: &'a mut bool,
    pub allow_watch: bool,
    pub catch_up: &'a mut bool,
    pub skip_on_battery: &'a mut bool,
    /// When the job last started, for "next run".
    pub last: Option<u64>,
}

pub fn show(ui: &mut egui::Ui, e: &mut Edit, x: Extras, now: u64) {
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::CALENDAR, "How often");
        style::segmented(
            ui,
            &mut e.mode,
            &[
                (Mode::Manual, icon::HAND, "Only when I click Run"),
                (Mode::Repeat, icon::REPEAT, "Repeat"),
                (Mode::Weekly, icon::CALENDAR, "Days of the week"),
                (Mode::Monthly, icon::CALENDAR, "Days of the month"),
            ],
        );
        ui.add_space(10.0);
        match e.mode {
            Mode::Manual => {}
            Mode::Repeat => repeat(ui, e),
            Mode::Weekly => {
                row(ui, "On", |ui| {
                    style::days(ui, &mut e.days);
                });
                row(ui, "At", |ui| times(ui, &mut e.times));
            }
            Mode::Monthly => {
                row(ui, "On day", |ui| month_days(ui, &mut e.month_days));
                row(ui, "At", |ui| times(ui, &mut e.times));
            }
        }
    });
    ui.add_space(10.0);

    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        style::title(ui, icon::SLIDERS, "Also");
        if x.allow_watch {
            style::switch_row(ui, x.watch, icon::EYE, "Run when files change");
        } else {
            ui.label(
                RichText::new("Full partition backups run on a schedule or manually (not on every file change).")
                    .size(12.5)
                    .color(MUTED),
            );
        }
        if matches!(e.mode, Mode::Weekly | Mode::Monthly) {
            style::switch_row(ui, x.catch_up, icon::HISTORY, "Catch up if the PC was off");
        }
        if e.mode != Mode::Manual || (x.allow_watch && *x.watch) {
            style::switch_row(ui, x.skip_on_battery, icon::BATTERY, "Wait while on battery");
        }
    });
    ui.add_space(10.0);

    let sched = match e.build() {
        Ok(s) => s,
        Err(err) => {
            ui.colored_label(style::RED, style::label(icon::WARNING, &err));
            return;
        }
    };
    if sched == Schedule::Manual {
        return;
    }
    style::card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            style::title(ui, icon::CLOCK, "Coming up");
            if let Some(next) = sched.next_run(x.last, now, *x.catch_up) {
                ui.add_space(12.0);
                style::badge(ui, &next_words(next, now), Color32::WHITE, style::ACCENT_BG);
            }
        });
        ui.add_space(4.0);
        week(ui, &sched, now);
    });
}

/// A labelled line in the "How often" card.
fn row(ui: &mut egui::Ui, name: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(Vec2::new(70.0, 30.0), Sense::hover());
        ui.painter().text(
            r.left_center(),
            egui::Align2::LEFT_CENTER,
            name,
            egui::FontId::proportional(14.0),
            MUTED,
        );
        add(ui);
    });
    ui.add_space(4.0);
}

fn repeat(ui: &mut egui::Ui, e: &mut Edit) {
    row(ui, "Every", |ui| {
        for (n, unit, text) in [
            (15, Unit::Minutes, "15 min"),
            (30, Unit::Minutes, "30 min"),
            (1, Unit::Hours, "1 hour"),
            (2, Unit::Hours, "2 hours"),
            (4, Unit::Hours, "4 hours"),
            (6, Unit::Hours, "6 hours"),
            (12, Unit::Hours, "12 hours"),
        ] {
            let sel = e.every == n && e.unit == unit;
            if ui.add(egui::Button::new(text).selected(sel)).clicked() {
                (e.every, e.unit) = (n, unit);
            }
        }
        ui.add_space(10.0);
        ui.add(
            egui::DragValue::new(&mut e.every)
                .range(1..=if e.unit == Unit::Minutes { 1440 } else { 168 })
                .speed(0.2),
        );
        egui::ComboBox::from_id_salt("repeat_unit")
            .selected_text(match e.unit {
                Unit::Minutes => "minutes",
                Unit::Hours => "hours",
            })
            .width(90.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut e.unit, Unit::Minutes, "minutes");
                ui.selectable_value(&mut e.unit, Unit::Hours, "hours");
            });
    });
    row(ui, "On", |ui| {
        style::days(ui, &mut e.repeat_days);
    });
    row(ui, "Hours", |ui| {
        let mut all_day = !e.window_on;
        if ui.add(egui::Button::new("All day").selected(all_day)).clicked() {
            all_day = true;
        }
        if ui
            .add(egui::Button::new("Only between").selected(!all_day))
            .clicked()
        {
            all_day = false;
        }
        e.window_on = !all_day;
        if e.window_on {
            ui.add_space(6.0);
            style::time(ui, "win_from", &mut e.from);
            ui.label(RichText::new(icon::FORWARD).color(MUTED));
            style::time(ui, "win_until", &mut e.until);
        }
    });
}

fn times(ui: &mut egui::Ui, times: &mut Vec<u32>) {
    let mut remove = None;
    let n = times.len();
    for (i, t) in times.iter_mut().enumerate() {
        egui::Frame::new()
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(3, 2))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    style::time(ui, ("time", i), t);
                    if n > 1 && style::icon_button(ui, icon::CLOSE, "Remove this time").clicked()
                    {
                        remove = Some(i);
                    }
                });
            });
    }
    if let Some(i) = remove {
        times.remove(i);
    }
    if style::button(ui, icon::ADD, "Add a time").clicked() {
        let mut t = times.last().map_or(12 * 60, |t| (t + 6 * 60) % 1440);
        while times.contains(&t) {
            t = (t + 60) % 1440;
        }
        times.push(t);
    }
}

fn month_days(ui: &mut egui::Ui, days: &mut Vec<u8>) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        let mut toggle = |ui: &mut egui::Ui, d: u8, text: &str, w: f32| {
            let on = days.contains(&d);
            let b = egui::Button::new(
                RichText::new(text).color(if on { Color32::WHITE } else { MUTED }),
            )
            .fill(if on { ACCENT } else { SURFACE2 })
            .corner_radius(6)
            .min_size(Vec2::new(w, 30.0));
            if ui.add(b).clicked() {
                if on {
                    days.retain(|x| *x != d);
                } else {
                    days.push(d);
                }
            }
        };
        for week in 0..5u8 {
            ui.horizontal(|ui| {
                for k in 1..=7u8 {
                    let d = week * 7 + k;
                    if d <= 31 {
                        toggle(ui, d, &d.to_string(), 36.0);
                    }
                }
                if week == 4 {
                    toggle(ui, 0, "Last day", 84.0);
                }
            });
        }
    });
}

/// Seven rows, today first, each a 24-hour line with a mark per run.
fn week(ui: &mut egui::Ui, s: &Schedule, now: u64) {
    let Some(l) = Local::of(now) else { return };
    let midnight = now - (l.hour as u64 * 3600 + l.minute as u64 * 60 + l.second as u64);
    let label_w = 120.0;
    let w = (ui.available_width() - label_w - 16.0).max(200.0);
    // Hour labels.
    ui.horizontal(|ui| {
        ui.add_space(label_w);
        let (r, _) = ui.allocate_exact_size(Vec2::new(w, 16.0), Sense::hover());
        for h in (0..=24).step_by(3) {
            let x = r.left() + w * h as f32 / 24.0;
            ui.painter().text(
                egui::pos2(x, r.center().y),
                egui::Align2::CENTER_CENTER,
                format!("{h:02}"),
                egui::FontId::proportional(11.0),
                MUTED,
            );
        }
    });
    for k in 0..7u64 {
        let start = midnight + k * 86_400;
        let runs = s.runs_between(start, start + 86_400);
        ui.horizontal(|ui| {
            let name = match k {
                0 => "Today".to_string(),
                1 => "Tomorrow".to_string(),
                _ => day_name(start + 43_200),
            };
            let (lr, _) = ui.allocate_exact_size(Vec2::new(label_w, 22.0), Sense::hover());
            ui.painter().text(
                lr.left_center(),
                egui::Align2::LEFT_CENTER,
                name,
                egui::FontId::proportional(13.5),
                if runs.is_empty() { MUTED } else { style::TEXT },
            );
            timeline(ui, &runs, start, 86_400, w, 22.0, Some(now));
        });
    }
}

/// A bar spanning `span` seconds from `start`, with a tick per run time.
pub fn timeline(
    ui: &mut egui::Ui,
    runs: &[u64],
    start: u64,
    span: u64,
    w: f32,
    h: f32,
    now: Option<u64>,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 5, FIELD);
    // Light lines every 6 hours (each day when the span is longer).
    let step = if span > 86_400 { 86_400 } else { 6 * 3600 };
    let mut t = step;
    while t < span {
        let x = r.left() + w * t as f32 / span as f32;
        p.line_segment(
            [egui::pos2(x, r.top() + 3.0), egui::pos2(x, r.bottom() - 3.0)],
            Stroke::new(1.0, BORDER),
        );
        t += step;
    }
    for &run in runs {
        if run < start || run >= start + span {
            continue;
        }
        let x = r.left() + w * (run - start) as f32 / span as f32;
        let tick = egui::Rect::from_min_max(
            egui::pos2(x - 1.5, r.top() + 3.0),
            egui::pos2(x + 1.5, r.bottom() - 3.0),
        );
        p.rect_filled(tick, 1, ACCENT);
    }
    if let Some(n) = now
        && n >= start
        && n < start + span
    {
        let x = r.left() + w * (n - start) as f32 / span as f32;
        p.line_segment(
            [egui::pos2(x, r.top()), egui::pos2(x, r.bottom())],
            Stroke::new(1.5, style::AMBER),
        );
    }
    resp
}

/// "Next: Mon 23 Nov 09:30 · in 1 day", or "Due now".
pub fn next_words(t: u64, now: u64) -> String {
    if t <= now + 30 {
        "Due now".into()
    } else {
        format!("Next: {}  ·  {}", when(t, now), until(t, now))
    }
}

/// "Sat 23 Nov".
pub fn day_name(t: u64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    match Local::of(t) {
        Some(l) => {
            let wd = (l.days() + 3).rem_euclid(7) as usize;
            format!(
                "{} {} {}",
                btu_jobs::schedule::DAY_SHORT[wd],
                l.day,
                MONTHS[(l.month as usize).saturating_sub(1) % 12]
            )
        }
        None => String::new(),
    }
}

/// "Today 14:00", "Tomorrow 02:30", "Sat 23 Nov 02:30".
pub fn when(t: u64, now: u64) -> String {
    let (Some(l), Some(n)) = (Local::of(t), Local::of(now)) else {
        return String::new();
    };
    let day = match l.days() - n.days() {
        0 => "Today".to_string(),
        1 => "Tomorrow".to_string(),
        _ => day_name(t),
    };
    if t <= now + 30 {
        return "Now".into();
    }
    format!("{day} {:02}:{:02}", l.hour, l.minute)
}

/// "in 2 h 10 min".
pub fn until(t: u64, now: u64) -> String {
    let s = t.saturating_sub(now);
    if s < 60 {
        "now".into()
    } else if s < 3600 {
        format!("in {} min", s / 60)
    } else if s < 86_400 {
        let (h, m) = (s / 3600, (s % 3600) / 60);
        if m == 0 {
            format!("in {h} h")
        } else {
            format!("in {h} h {m} min")
        }
    } else {
        let d = (s + 43_200) / 86_400;
        format!("in {d} {}", if d == 1 { "day" } else { "days" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_survive_the_editor() {
        for s in [
            "manual",
            "every 30m",
            "every 2h mon-fri 08:00-18:00",
            "daily 02:30,14:00",
            "weekly mon,thu 21:00",
            "monthly 1,15,last 03:00",
        ] {
            let sched = Schedule::parse(s).unwrap();
            assert_eq!(Edit::new(&sched).build().unwrap(), sched, "{s}");
        }
    }

    #[test]
    fn all_seven_days_is_daily_and_no_days_is_an_error() {
        let mut e = Edit::new(&Schedule::parse("weekly mon 09:00").unwrap());
        e.days = ALL_DAYS.to_vec();
        assert_eq!(e.build().unwrap(), Schedule::Daily { times: vec![540] });
        e.days.clear();
        assert!(e.build().is_err());
        // Modes keep their own settings.
        e.mode = Mode::Repeat;
        assert!(matches!(e.build().unwrap(), Schedule::Every { minutes: 60, .. }));
    }
}

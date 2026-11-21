//! When a job runs by itself.
//!
//! Missed runs (the computer was off or asleep) are caught up as soon as the
//! agent next checks, so a daily job never silently skips a day, unless the
//! job says not to (`catch_up` off): then a run more than a few minutes late
//! is skipped and the job waits for its next time.

use std::fmt;

use btu_core::time::Local;
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Schedule {
    /// Only when started by hand (or by the file watcher).
    #[default]
    Manual,
    /// Every `minutes`; only on `days` (0 = Monday ... 6 = Sunday; empty =
    /// every day) and only inside `window` if set.
    Every {
        minutes: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        days: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<Window>,
    },
    /// Every day at each of `times` (minutes after local midnight, sorted,
    /// deduped).
    Daily {
        #[serde(alias = "minute", default, deserialize_with = "one_or_many")]
        times: Vec<u32>,
    },
    /// On `days` (0 = Monday ... 6 = Sunday) at each of `times`.
    Weekly {
        days: Vec<u8>,
        #[serde(alias = "minute", default, deserialize_with = "one_or_many")]
        times: Vec<u32>,
    },
    /// On days of the month `days` (1..=31; 0 = the last day of the month) at
    /// each of `times`. A day the month doesn't have (31 in April) is skipped
    /// that month.
    Monthly { days: Vec<u8>, times: Vec<u32> },
}

/// A time of day range, in minutes after local midnight. `until < from`
/// means it runs past midnight (22:00-02:00); the hours after midnight then
/// belong to the day the window started on. `until` itself is outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub from: u32,
    pub until: u32,
}

impl Window {
    /// How long the window is open, in minutes (`from == until`: all day).
    pub fn minutes(&self) -> u32 {
        let (f, u) = (self.from % 1440, self.until % 1440);
        if u > f { u - f } else { u + 1440 - f }
    }
}

/// Short day names, Monday first, for labels.
pub const DAY_SHORT: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const DAY_NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// With `catch_up` off, a slot is still run if it is less late than this.
const GRACE: u64 = 15 * 60;
/// How far `next_run` and `latest_slot` look, in days.
const LOOK_DAYS: i64 = 400;
/// The most start times `runs_between` returns.
const MAX_RUNS: usize = 2000;

/// Old configs stored one `minute`; new ones a list of `times`.
fn one_or_many<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Times {
        One(u32),
        Many(Vec<u32>),
    }
    let mut v = match Times::deserialize(d)? {
        Times::One(m) => vec![m],
        Times::Many(v) => v,
    };
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

/// One local calendar day.
#[derive(Debug, Clone, Copy)]
struct Day {
    midnight: u64,
    noon: u64,
    /// 0 = Monday.
    weekday: u8,
    /// Day of the month, 1..=31.
    mday: u8,
}

fn since_midnight(l: &Local) -> u64 {
    l.hour as u64 * 3600 + l.minute as u64 * 60 + l.second as u64
}

/// Local midnight of the day `t` is in.
fn midnight_of(t: u64) -> Option<u64> {
    let l = Local::of(t)?;
    t.checked_sub(since_midnight(&l))
}

impl Day {
    /// The day `k` days after the one starting at `base` (a local midnight).
    fn at(base: u64, k: i64) -> Option<Day> {
        let noon = u64::try_from(base as i64 + k * 86_400 + 43_200).ok()?;
        let l = Local::of(noon)?;
        Some(Day {
            midnight: noon.checked_sub(since_midnight(&l))?,
            noon,
            weekday: (l.days() + 3).rem_euclid(7) as u8,
            mday: l.day as u8,
        })
    }

    fn is_last_of_month(&self) -> bool {
        Local::of(self.noon + 86_400).is_some_and(|l| l.day == 1)
    }

    fn at_minute(&self, m: u32) -> u64 {
        self.midnight + m as u64 * 60
    }
}

impl Schedule {
    /// Parse `manual`, `every 30m`, `every 2h`, `every 1h mon-fri
    /// 08:00-18:00`, `daily 02:30`, `daily 02:30,14:00`, `weekly mon,thu
    /// 21:00`, `weekly mon-fri 09:00,21:00`, `monthly 1,15,last 03:00`.
    pub fn parse(s: &str) -> Result<Schedule, String> {
        let words: Vec<String> = s.split_whitespace().map(str::to_lowercase).collect();
        let w: Vec<&str> = words.iter().map(String::as_str).collect();
        let bad = || {
            format!(
                "can't read schedule '{s}'; use manual, 'every 30m', 'every 2h', \
                 'every 1h mon-fri 08:00-18:00', 'daily 02:30', 'daily 02:30,14:00', \
                 'weekly mon,thu 21:00' or 'monthly 1,15,last 03:00'"
            )
        };
        match w.as_slice() {
            ["manual"] => Ok(Schedule::Manual),
            ["every", n, rest @ ..] => {
                let (num, unit) =
                    n.split_at(n.find(|c: char| !c.is_ascii_digit()).unwrap_or(n.len()));
                let num: u32 = num.parse().map_err(|_| bad())?;
                let minutes = match unit {
                    "m" | "min" => num,
                    "h" => num.checked_mul(60).ok_or_else(bad)?,
                    _ => return Err(bad()),
                };
                if minutes == 0 {
                    return Err(bad());
                }
                let (mut days, mut window) = (None, None);
                for tok in rest {
                    if tok.contains(':') {
                        if window.is_some() {
                            return Err(bad());
                        }
                        window = Some(parse_window(tok).ok_or_else(bad)?);
                    } else {
                        if days.is_some() {
                            return Err(bad());
                        }
                        days = Some(parse_days(tok).ok_or_else(bad)?);
                    }
                }
                let mut days = days.unwrap_or_default();
                if days.len() == 7 {
                    days.clear();
                }
                Ok(Schedule::Every {
                    minutes,
                    days,
                    window,
                })
            }
            ["daily", t] => Ok(Schedule::Daily {
                times: parse_times(t).ok_or_else(bad)?,
            }),
            ["weekly", d, t] => Ok(Schedule::Weekly {
                days: parse_days(d).ok_or_else(bad)?,
                times: parse_times(t).ok_or_else(bad)?,
            }),
            ["monthly", d, t] => Ok(Schedule::Monthly {
                days: parse_month_days(d).ok_or_else(bad)?,
                times: parse_times(t).ok_or_else(bad)?,
            }),
            _ => Err(bad()),
        }
    }

    /// The times of day of a daily, weekly or monthly schedule.
    fn slot_times(&self) -> &[u32] {
        match self {
            Schedule::Daily { times }
            | Schedule::Weekly { times, .. }
            | Schedule::Monthly { times, .. } => times,
            Schedule::Manual | Schedule::Every { .. } => &[],
        }
    }

    /// Does a daily, weekly or monthly schedule run on this day?
    fn runs_on(&self, d: &Day) -> bool {
        match self {
            Schedule::Daily { .. } => true,
            Schedule::Weekly { days, .. } => days.contains(&d.weekday),
            Schedule::Monthly { days, .. } => {
                days.contains(&d.mday) || (days.contains(&0) && d.is_last_of_month())
            }
            Schedule::Manual | Schedule::Every { .. } => false,
        }
    }

    /// The most recent moment at or before `now` when a daily, weekly or
    /// monthly job should have started.
    fn latest_slot(&self, now: u64) -> Option<u64> {
        let times = self.slot_times();
        if times.is_empty() {
            return None;
        }
        let base = midnight_of(now)?;
        for k in 0..=LOOK_DAYS {
            let d = Day::at(base, -k)?;
            if !self.runs_on(&d) {
                continue;
            }
            let best = times
                .iter()
                .map(|&m| d.at_minute(m))
                .filter(|&t| t <= now)
                .max();
            if best.is_some() {
                return best;
            }
        }
        None
    }

    /// The first slot after `now` of a daily, weekly or monthly job.
    fn next_slot(&self, now: u64) -> Option<u64> {
        let times = self.slot_times();
        if times.is_empty() {
            return None;
        }
        let base = midnight_of(now)?;
        for k in 0..=LOOK_DAYS {
            let d = Day::at(base, k)?;
            if !self.runs_on(&d) {
                continue;
            }
            let best = times
                .iter()
                .map(|&m| d.at_minute(m))
                .filter(|&t| t > now)
                .min();
            if best.is_some() {
                return best;
            }
        }
        None
    }

    /// Should a job that last started at `last` (Unix seconds) run now?
    ///
    /// Daily, weekly and monthly jobs are due when their latest time at or
    /// before `now` came after `last`; with `catch_up` off only while that
    /// time is less than 15 minutes ago. Repeating jobs are due once
    /// `minutes` have passed, on their days and inside their window.
    pub fn is_due(&self, last: Option<u64>, now: u64, catch_up: bool) -> bool {
        match self {
            Schedule::Manual => false,
            Schedule::Every {
                minutes,
                days,
                window,
            } => {
                last.is_none_or(|l| now >= l + *minutes as u64 * 60)
                    && every_allows(days, window, now)
            }
            _ => match self.latest_slot(now) {
                Some(slot) => {
                    last.is_none_or(|l| l < slot) && (catch_up || now - slot < GRACE)
                }
                None => false,
            },
        }
    }

    /// When the job will next start: `now` if it is due now. `None` for
    /// manual jobs, or if nothing is due within about 400 days.
    pub fn next_run(&self, last: Option<u64>, now: u64, catch_up: bool) -> Option<u64> {
        if *self == Schedule::Manual {
            return None;
        }
        if self.is_due(last, now, catch_up) {
            return Some(now);
        }
        match self {
            Schedule::Every {
                minutes,
                days,
                window,
            } => {
                let from = last.map_or(now, |l| (l + *minutes as u64 * 60).max(now));
                every_next_allowed(days, window, from)
            }
            _ => self.next_slot(now),
        }
    }

    /// The nominal start times in `[from, to)`, sorted, at most 2000. For a
    /// repeating job these start at its window's start (or midnight) on each
    /// of its days and step by `minutes` while inside the window.
    pub fn runs_between(&self, from: u64, to: u64) -> Vec<u64> {
        let mut out = Vec::new();
        let Some(base) = midnight_of(from) else {
            return out;
        };
        if from >= to {
            return out;
        }
        // Start a day early: yesterday's overnight window reaches into today.
        let mut k = -1;
        while out.len() < MAX_RUNS {
            let Some(d) = Day::at(base, k) else { break };
            if d.midnight >= to {
                break;
            }
            k += 1;
            match self {
                Schedule::Manual => break,
                Schedule::Every {
                    minutes,
                    days,
                    window,
                } => {
                    if *minutes == 0 {
                        break;
                    }
                    let Some((start, end)) = every_span(days, window, &d) else {
                        continue;
                    };
                    let mut t = start;
                    while t < end && t < to && out.len() < MAX_RUNS {
                        if t >= from {
                            out.push(t);
                        }
                        t += *minutes as u64 * 60;
                    }
                }
                _ => {
                    if self.runs_on(&d) {
                        out.extend(
                            self.slot_times()
                                .iter()
                                .map(|&m| d.at_minute(m))
                                .filter(|t| (from..to).contains(t)),
                        );
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out.truncate(MAX_RUNS);
        out
    }

    /// A short label in everyday words: "Every 30 min", "Every day at
    /// 02:30", "Weekdays at 09:00", "Monthly on the 1st and 15th at 03:00".
    pub fn describe(&self) -> String {
        match self {
            Schedule::Manual => "Manual".into(),
            Schedule::Every {
                minutes,
                days,
                window,
            } => {
                let mut s = match minutes {
                    60 => "Every hour".to_string(),
                    m if m % 60 == 0 => format!("Every {} hours", m / 60),
                    m => format!("Every {m} min"),
                };
                let d = sorted_days(days);
                if !d.is_empty() && d.len() < 7 {
                    s.push_str(", ");
                    s.push_str(&day_words(&d));
                }
                if let Some(w) = window {
                    s.push_str(&format!(", {}–{}", hhmm(w.from), hhmm(w.until)));
                }
                s
            }
            Schedule::Daily { times } => with_times("Every day".into(), times),
            Schedule::Weekly { days, times } => {
                let d = sorted_days(days);
                let head = match d.as_slice() {
                    [] => return "Weekly, no days chosen".into(),
                    [0, 1, 2, 3, 4, 5, 6] => "Every day".to_string(),
                    [0, 1, 2, 3, 4] => "Weekdays".to_string(),
                    [5, 6] => "Weekends".to_string(),
                    _ => day_words(&d),
                };
                with_times(head, times)
            }
            Schedule::Monthly { days, times } => {
                let mut d: Vec<u8> = days.iter().copied().filter(|&d| d <= 31).collect();
                d.sort_unstable();
                d.dedup();
                if d.is_empty() {
                    return "Monthly, no days chosen".into();
                }
                let mut words: Vec<String> = d
                    .iter()
                    .filter(|&&d| d != 0)
                    .map(|&d| ordinal(d))
                    .collect();
                if d.contains(&0) {
                    words.push("last day".into());
                }
                with_times(format!("Monthly on the {}", join_and(&words)), times)
            }
        }
    }
}

/// When a repeating job is allowed to run on day `d`: from its window's
/// start (or midnight) for the window's length (or a day).
fn every_span(days: &[u8], window: &Option<Window>, d: &Day) -> Option<(u64, u64)> {
    if !days.is_empty() && !days.contains(&d.weekday) {
        return None;
    }
    let (start, len) = window.map_or((0, 1440), |w| (w.from % 1440, w.minutes()));
    let s = d.at_minute(start);
    Some((s, s + len as u64 * 60))
}

/// May a repeating job start at `t`?
fn every_allows(days: &[u8], window: &Option<Window>, t: u64) -> bool {
    if days.is_empty() && window.is_none() {
        return true;
    }
    let Some(base) = midnight_of(t) else {
        return false;
    };
    (-1..=0).any(|k| {
        Day::at(base, k)
            .and_then(|d| every_span(days, window, &d))
            .is_some_and(|(s, e)| s <= t && t < e)
    })
}

/// The first moment at or after `t` a repeating job may start.
fn every_next_allowed(days: &[u8], window: &Option<Window>, t: u64) -> Option<u64> {
    if days.is_empty() && window.is_none() {
        return Some(t);
    }
    let base = midnight_of(t)?;
    for k in -1..=LOOK_DAYS {
        let d = Day::at(base, k)?;
        if let Some((s, e)) = every_span(days, window, &d)
            && t < e
        {
            return Some(s.max(t));
        }
    }
    None
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// `02:30,14:00` -> sorted, deduped minutes.
fn parse_times(s: &str) -> Option<Vec<u32>> {
    let mut v = s
        .split(',')
        .map(parse_hhmm)
        .collect::<Option<Vec<u32>>>()?;
    v.sort_unstable();
    v.dedup();
    Some(v)
}

/// `08:00-18:00`.
fn parse_window(s: &str) -> Option<Window> {
    let (a, b) = s.split_once('-')?;
    let w = Window {
        from: parse_hhmm(a)?,
        until: parse_hhmm(b)?,
    };
    (w.from != w.until).then_some(w)
}

fn day_index(name: &str) -> Option<u8> {
    if name.len() < 2 {
        return None;
    }
    DAY_NAMES
        .iter()
        .position(|n| name.starts_with(n))
        .map(|i| i as u8)
}

/// `mon,thu`, `mon-fri`, `fri-mon` (wrapping), `weekdays`, `weekends`.
fn parse_days(s: &str) -> Option<Vec<u8>> {
    let mut d = Vec::new();
    for item in s.split(',') {
        match item {
            "weekdays" => d.extend(0..5),
            "weekends" => d.extend([5, 6]),
            _ => match item.split_once('-') {
                Some((a, b)) => {
                    let (a, b) = (day_index(a)?, day_index(b)?);
                    let mut i = a;
                    loop {
                        d.push(i);
                        if i == b {
                            break;
                        }
                        i = (i + 1) % 7;
                    }
                }
                None => d.push(day_index(item)?),
            },
        }
    }
    d.sort_unstable();
    d.dedup();
    Some(d)
}

/// `1,15,last`.
fn parse_month_days(s: &str) -> Option<Vec<u8>> {
    let mut d = Vec::new();
    for item in s.split(',') {
        d.push(match item {
            "last" => 0,
            n => n.parse::<u8>().ok().filter(|n| (1..=31).contains(n))?,
        });
    }
    d.sort_unstable();
    d.dedup();
    Some(d)
}

fn hhmm(m: u32) -> String {
    format!("{:02}:{:02}", (m / 60) % 24, m % 60)
}

fn sorted_days(days: &[u8]) -> Vec<u8> {
    let mut d: Vec<u8> = days.iter().copied().filter(|&d| d < 7).collect();
    d.sort_unstable();
    d.dedup();
    d
}

/// Runs of three or more days in a row as ranges, the rest one by one:
/// `[0,1,2,3,4,6]` -> `["mon-fri", "sun"]` (with `sep` = "-").
fn day_runs(days: &[u8], names: &[&str; 7], sep: &str) -> Vec<String> {
    let d = sorted_days(days);
    let mut out = Vec::new();
    let mut i = 0;
    while i < d.len() {
        let mut j = i;
        while j + 1 < d.len() && d[j + 1] == d[j] + 1 {
            j += 1;
        }
        if j - i >= 2 {
            out.push(format!(
                "{}{sep}{}",
                names[d[i] as usize],
                names[d[j] as usize]
            ));
        } else {
            out.extend(d[i..=j].iter().map(|&x| names[x as usize].to_string()));
        }
        i = j + 1;
    }
    out
}

fn day_words(days: &[u8]) -> String {
    day_runs(days, &DAY_SHORT, "–").join(", ")
}

fn ordinal(n: u8) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// "a", "a and b", "a, b and c".
fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn with_times(head: String, times: &[u32]) -> String {
    let mut t = times.to_vec();
    t.sort_unstable();
    t.dedup();
    if t.is_empty() {
        return format!("{head}, no time chosen");
    }
    let words: Vec<String> = t.iter().map(|&m| hhmm(m)).collect();
    format!("{head} at {}", join_and(&words))
}

fn times_str(times: &[u32]) -> String {
    let mut t = times.to_vec();
    t.sort_unstable();
    t.dedup();
    t.iter().map(|&m| hhmm(m)).collect::<Vec<_>>().join(",")
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Schedule::Manual => f.write_str("manual"),
            Schedule::Every {
                minutes,
                days,
                window,
            } => {
                if minutes % 60 == 0 {
                    write!(f, "every {}h", minutes / 60)?;
                } else {
                    write!(f, "every {minutes}m")?;
                }
                if !days.is_empty() {
                    write!(f, " {}", day_runs(days, &DAY_NAMES, "-").join(","))?;
                }
                if let Some(w) = window {
                    write!(f, " {}-{}", hhmm(w.from), hhmm(w.until))?;
                }
                Ok(())
            }
            Schedule::Daily { times } => write!(f, "daily {}", times_str(times)),
            Schedule::Weekly { days, times } => write!(
                f,
                "weekly {} {}",
                day_runs(days, &DAY_NAMES, "-").join(","),
                times_str(times)
            ),
            Schedule::Monthly { days, times } => {
                let mut d: Vec<u8> = days.to_vec();
                d.sort_unstable();
                d.dedup();
                let mut words: Vec<String> = d
                    .iter()
                    .filter(|&&d| d != 0)
                    .map(u8::to_string)
                    .collect();
                if d.contains(&0) {
                    words.push("last".into());
                }
                write!(f, "monthly {} {}", words.join(","), times_str(times))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    /// Local midnight of NOW's day.
    fn base() -> u64 {
        midnight_of(NOW).unwrap()
    }

    fn day(k: i64) -> Day {
        Day::at(base(), k).unwrap()
    }

    /// Local time `h:m` on the day `k` days after NOW's.
    fn at(k: i64, h: u32, m: u32) -> u64 {
        day(k).at_minute(h * 60 + m)
    }

    fn every(minutes: u32, days: Vec<u8>, window: Option<(u32, u32)>) -> Schedule {
        Schedule::Every {
            minutes,
            days,
            window: window.map(|(from, until)| Window { from, until }),
        }
    }

    #[test]
    fn parse_and_show() {
        for s in [
            "manual",
            "every 30m",
            "every 2h",
            "every 90m",
            "every 1h mon-fri 08:00-18:00",
            "every 15m sat,sun",
            "every 2h 22:00-02:00",
            "daily 02:30",
            "daily 02:30,14:00",
            "weekly mon,thu 21:00",
            "weekly mon,thu 09:00,21:00",
            "weekly mon-fri,sun 09:00",
            "monthly 1,15,last 03:00",
            "monthly last 03:00,15:30",
        ] {
            assert_eq!(Schedule::parse(s).unwrap().to_string(), s);
        }
        assert_eq!(
            Schedule::parse("every 90min").unwrap(),
            every(90, vec![], None)
        );
        assert_eq!(
            Schedule::parse("Weekly Thursday,mon 9:05")
                .unwrap()
                .to_string(),
            "weekly mon,thu 09:05"
        );
        // Days and window in either order; all seven days means every day.
        assert_eq!(
            Schedule::parse("every 1h 08:00-18:00 mon-fri").unwrap(),
            every(60, vec![0, 1, 2, 3, 4], Some((480, 1080)))
        );
        assert_eq!(
            Schedule::parse("every 1h mon-sun").unwrap(),
            every(60, vec![], None)
        );
        assert_eq!(
            Schedule::parse("weekly fri-mon 10:00").unwrap(),
            Schedule::Weekly {
                days: vec![0, 4, 5, 6],
                times: vec![600]
            }
        );
        assert_eq!(
            Schedule::parse("weekly weekends 10:00").unwrap(),
            Schedule::Weekly {
                days: vec![5, 6],
                times: vec![600]
            }
        );
        assert_eq!(
            Schedule::parse("daily 14:00,02:30,14:00").unwrap(),
            Schedule::Daily {
                times: vec![150, 840]
            }
        );
        assert_eq!(
            Schedule::parse("monthly last,15,1 03:00").unwrap(),
            Schedule::Monthly {
                days: vec![0, 1, 15],
                times: vec![180]
            }
        );
        for bad in [
            "",
            "daily",
            "daily 25:00",
            "daily 02:30,",
            "every 0m",
            "every 5x",
            "every 1h mon xyz",
            "every 1h mon tue",
            "every 1h 08:00-18:00 09:00-10:00",
            "every 1h 08:00-08:00",
            "weekly xyz 10:00",
            "weekly mon",
            "monthly 32 03:00",
            "monthly 0 03:00",
            "monthly 1",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn old_json_loads() {
        let load = |s: &str| serde_json::from_str::<Schedule>(s).unwrap();
        assert_eq!(load(r#"{"type":"manual"}"#), Schedule::Manual);
        assert_eq!(
            load(r#"{"type":"every","minutes":30}"#),
            every(30, vec![], None)
        );
        assert_eq!(
            load(r#"{"type":"daily","minute":150}"#),
            Schedule::Daily { times: vec![150] }
        );
        assert_eq!(
            load(r#"{"type":"weekly","days":[0,3],"minute":1260}"#),
            Schedule::Weekly {
                days: vec![0, 3],
                times: vec![1260]
            }
        );
        // New files store `times`, sorted.
        assert_eq!(
            load(r#"{"type":"daily","times":[840,150]}"#),
            Schedule::Daily {
                times: vec![150, 840]
            }
        );
    }

    #[test]
    fn serde_round_trip() {
        for s in [
            Schedule::Manual,
            every(30, vec![], None),
            every(60, vec![0, 4], Some((1320, 120))),
            Schedule::Daily {
                times: vec![150, 840],
            },
            Schedule::Weekly {
                days: vec![0, 3],
                times: vec![1260],
            },
            Schedule::Monthly {
                days: vec![0, 1, 15],
                times: vec![180],
            },
        ] {
            let json = serde_json::to_string(&s).unwrap();
            assert!(!json.contains("minute\""), "{json}");
            assert_eq!(serde_json::from_str::<Schedule>(&json).unwrap(), s, "{json}");
        }
        assert_eq!(
            serde_json::to_string(&every(30, vec![], None)).unwrap(),
            r#"{"type":"every","minutes":30}"#
        );
        assert_eq!(
            serde_json::to_string(&Schedule::Daily { times: vec![150] }).unwrap(),
            r#"{"type":"daily","times":[150]}"#
        );
    }

    #[test]
    fn describe() {
        let d = |s: &str| Schedule::parse(s).unwrap().describe();
        assert_eq!(d("manual"), "Manual");
        assert_eq!(d("every 30m"), "Every 30 min");
        assert_eq!(d("every 1h"), "Every hour");
        assert_eq!(
            d("every 2h mon-fri 08:00-18:00"),
            "Every 2 hours, Mon–Fri, 08:00–18:00"
        );
        assert_eq!(d("daily 02:30"), "Every day at 02:30");
        assert_eq!(d("daily 02:30,14:00"), "Every day at 02:30 and 14:00");
        assert_eq!(
            d("daily 02:30,14:00,20:00"),
            "Every day at 02:30, 14:00 and 20:00"
        );
        assert_eq!(d("weekly mon,thu 21:00"), "Mon, Thu at 21:00");
        assert_eq!(d("weekly mon-fri 09:00"), "Weekdays at 09:00");
        assert_eq!(d("weekly sat,sun 10:00"), "Weekends at 10:00");
        assert_eq!(d("weekly mon-wed,fri 10:00"), "Mon–Wed, Fri at 10:00");
        assert_eq!(d("weekly mon-sun 10:00"), "Every day at 10:00");
        assert_eq!(
            d("monthly 1,15 03:00"),
            "Monthly on the 1st and 15th at 03:00"
        );
        assert_eq!(d("monthly last 03:00"), "Monthly on the last day at 03:00");
        assert_eq!(
            d("monthly 2,3,11,22,last 03:00"),
            "Monthly on the 2nd, 3rd, 11th, 22nd and last day at 03:00"
        );
    }

    #[test]
    fn due() {
        let now = NOW;
        let e = every(60, vec![], None);
        assert!(e.is_due(None, now, true));
        assert!(!e.is_due(Some(now - 3599), now, true));
        assert!(e.is_due(Some(now - 3600), now, true));
        assert!(!Schedule::Manual.is_due(None, now, true));

        // Daily: due once per day, whatever the local time zone is.
        let l = Local::of(now).unwrap();
        let m = l.hour as u32 * 60 + l.minute as u32;
        let daily = Schedule::Daily { times: vec![m] };
        let slot = daily.latest_slot(now).unwrap();
        assert!(slot <= now && now - slot < 60);
        assert!(daily.is_due(None, now, true));
        assert!(daily.is_due(Some(slot - 1), now, true));
        assert!(!daily.is_due(Some(slot), now, true));
        // An hour later it's still not due again.
        assert!(!daily.is_due(Some(slot), now + 3600, true));
        // A day later it is.
        assert!(daily.is_due(Some(slot), now + 86_400, true));

        // Weekly on today's weekday: same as daily for today.
        let wd = day(0).weekday;
        let weekly = Schedule::Weekly {
            days: vec![wd],
            times: vec![m],
        };
        assert_eq!(weekly.latest_slot(now), Some(slot));
        assert!(!weekly.is_due(Some(slot), now + 86_400, true));
        let other = Schedule::Weekly {
            days: vec![(wd + 1) % 7],
            times: vec![m],
        };
        assert_eq!(other.latest_slot(now), Some(slot - 6 * 86_400));
    }

    #[test]
    fn missed_runs_and_catch_up() {
        let daily = Schedule::Daily {
            times: vec![9 * 60, 15 * 60],
        };
        let yesterday = at(-1, 15, 0);
        // At noon, the 09:00 run was missed.
        assert!(daily.is_due(Some(yesterday), at(0, 12, 0), true));
        assert!(!daily.is_due(Some(yesterday), at(0, 12, 0), false));
        // ...but a few minutes late is still on time.
        assert!(daily.is_due(Some(yesterday), at(0, 9, 10), false));
        assert!(!daily.is_due(Some(yesterday), at(0, 9, 15), false));
        // A new job without catch-up waits for its first time.
        assert!(!daily.is_due(None, at(0, 12, 0), false));
        assert!(daily.is_due(None, at(0, 12, 0), true));
        // Done at 09:00: not due again until 15:00.
        assert!(!daily.is_due(Some(at(0, 9, 0)), at(0, 12, 0), true));
        assert!(daily.is_due(Some(at(0, 9, 0)), at(0, 15, 0), false));
    }

    #[test]
    fn windows_and_days() {
        let w = every(60, vec![], Some((8 * 60, 18 * 60)));
        assert!(w.is_due(None, at(0, 8, 0), true));
        assert!(w.is_due(None, at(0, 17, 59), true));
        assert!(!w.is_due(None, at(0, 18, 0), true));
        assert!(!w.is_due(None, at(0, 7, 59), true));

        // Overnight: 22:00-02:00.
        let night = every(60, vec![], Some((22 * 60, 2 * 60)));
        assert!(night.is_due(None, at(0, 23, 0), true));
        assert!(night.is_due(None, at(1, 1, 30), true));
        assert!(!night.is_due(None, at(1, 2, 0), true));
        assert!(!night.is_due(None, at(0, 21, 59), true));
        assert!(!night.is_due(None, at(0, 12, 0), true));

        // Only on day 0's weekday: the hours after midnight belong to day 0.
        let wd = day(0).weekday;
        let one = every(60, vec![wd], Some((22 * 60, 2 * 60)));
        assert!(one.is_due(None, at(0, 23, 0), true));
        assert!(one.is_due(None, at(1, 1, 0), true));
        assert!(!one.is_due(None, at(1, 23, 0), true));
        assert!(!one.is_due(None, at(0, 1, 0), true), "belongs to day -1");

        // Days without a window: all day on those days only.
        let days = every(30, vec![wd], None);
        assert!(days.is_due(None, at(0, 0, 0), true));
        assert!(days.is_due(None, at(0, 23, 59), true));
        assert!(!days.is_due(None, at(1, 12, 0), true));
        // Still waits `minutes` between runs.
        assert!(!days.is_due(Some(at(0, 12, 0)), at(0, 12, 29), true));
        assert!(days.is_due(Some(at(0, 12, 0)), at(0, 12, 30), true));
    }

    #[test]
    fn monthly() {
        // Find a 30-day month's last day.
        let (k30, d30) = (0..400)
            .map(|k| (k, day(k)))
            .find(|(_, d)| d.mday == 30 && d.is_last_of_month())
            .unwrap();
        let on31 = Schedule::Monthly {
            days: vec![31],
            times: vec![180],
        };
        // On the 30th of that month, the latest 31st was a month or more ago.
        let slot = on31.latest_slot(d30.noon).unwrap();
        assert_eq!(Local::of(slot).unwrap().day, 31);
        assert!(d30.noon - slot > 25 * 86_400);
        // No run in the 30-day month.
        let month_start = day(k30 - 29).midnight;
        assert_eq!(Local::of(month_start + 43_200).unwrap().day, 1);
        assert!(on31.runs_between(month_start, d30.midnight + 86_400).is_empty());

        // Last day of the month: 13 or 14 in 400 days, each before a 1st.
        let last = Schedule::Monthly {
            days: vec![0],
            times: vec![180],
        };
        let runs = last.runs_between(base(), base() + 400 * 86_400);
        assert!((13..=14).contains(&runs.len()), "{}", runs.len());
        for r in &runs {
            assert_eq!(Local::of(r + 86_400).unwrap().day, 1);
        }
        assert_eq!(last.latest_slot(d30.noon), Some(d30.at_minute(180)));

        let mid = Schedule::Monthly {
            days: vec![1, 15],
            times: vec![180, 600],
        };
        let runs = mid.runs_between(month_start, d30.midnight + 86_400);
        assert_eq!(runs.len(), 4);
        assert_eq!(runs[0], day(k30 - 29).at_minute(180));
    }

    #[test]
    fn runs_between_counts() {
        let (from, to) = (base(), day(7).midnight);
        let daily = Schedule::Daily {
            times: vec![150, 840],
        };
        assert_eq!(daily.runs_between(from, to).len(), 14);
        assert_eq!(daily.runs_between(from, day(3).midnight).len(), 6);
        let weekly = Schedule::parse("weekly mon,thu 09:00,21:00").unwrap();
        assert_eq!(weekly.runs_between(from, to).len(), 4);
        assert!(Schedule::Manual.runs_between(from, to).is_empty());

        // 08:00-18:00 hourly: 08:00 ... 17:00.
        let w = every(60, vec![], Some((480, 1080)));
        let one_day = w.runs_between(from, day(1).midnight);
        assert_eq!(one_day.len(), 10);
        assert_eq!(one_day[0], at(0, 8, 0));
        assert_eq!(*one_day.last().unwrap(), at(0, 17, 0));
        // Overnight: 00:00 and 01:00 from the evening before, 22:00, 23:00.
        let night = every(60, vec![], Some((22 * 60, 2 * 60)));
        let r = night.runs_between(from, day(1).midnight);
        assert_eq!(r, [at(0, 0, 0), at(0, 1, 0), at(0, 22, 0), at(0, 23, 0)]);
        // Plain every 30 min: 48 a day; capped at 2000.
        assert_eq!(
            every(30, vec![], None)
                .runs_between(from, day(1).midnight)
                .len(),
            48
        );
        assert_eq!(
            every(1, vec![], None).runs_between(from, to).len(),
            MAX_RUNS
        );
        // Sorted, inside the range.
        let r = every(45, vec![1, 3], None).runs_between(from + 1, to);
        assert!(r.windows(2).all(|p| p[0] < p[1]));
        assert!(r.iter().all(|&t| t > from && t < to));
    }

    #[test]
    fn next_run() {
        assert_eq!(Schedule::Manual.next_run(None, NOW, true), None);
        let daily = Schedule::Daily {
            times: vec![9 * 60, 15 * 60],
        };
        let noon = at(0, 12, 0);
        assert_eq!(daily.next_run(Some(at(0, 9, 0)), noon, true), Some(at(0, 15, 0)));
        assert_eq!(daily.next_run(Some(at(-1, 15, 0)), noon, true), Some(noon));
        // Missed and not caught up: the next time.
        assert_eq!(
            daily.next_run(Some(at(-1, 15, 0)), noon, false),
            Some(at(0, 15, 0))
        );
        assert_eq!(
            daily.next_run(Some(at(0, 15, 0)), at(0, 16, 0), true),
            Some(at(1, 9, 0))
        );

        let e = every(60, vec![], None);
        assert_eq!(e.next_run(None, noon, true), Some(noon));
        assert_eq!(e.next_run(Some(noon - 600), noon, true), Some(noon + 3000));

        // Window: after hours, the next morning; a long gap is cut short.
        let w = every(60, vec![], Some((480, 1080)));
        assert_eq!(w.next_run(None, at(0, 19, 0), true), Some(at(1, 8, 0)));
        assert_eq!(w.next_run(Some(at(0, 17, 30)), at(0, 17, 45), true), Some(at(1, 8, 0)));
        assert_eq!(w.next_run(Some(at(0, 9, 0)), at(0, 9, 30), true), Some(at(0, 10, 0)));
        // Days: the next allowed day.
        let wd = day(0).weekday;
        let d = every(60, vec![(wd + 2) % 7], Some((480, 1080)));
        assert_eq!(d.next_run(None, noon, true), Some(at(2, 8, 0)));

        let weekly = Schedule::Weekly {
            days: vec![(wd + 3) % 7],
            times: vec![600],
        };
        assert_eq!(weekly.next_run(Some(noon), noon, true), Some(at(3, 10, 0)));
        let empty = Schedule::Weekly {
            days: vec![],
            times: vec![600],
        };
        assert_eq!(empty.next_run(None, noon, true), None);
    }
}

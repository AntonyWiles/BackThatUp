//! When a job runs by itself.
//!
//! Missed runs (the computer was off or asleep) are caught up as soon as the
//! agent next checks, so a daily job never silently skips a day.

use std::fmt;

use btu_core::time::Local;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Schedule {
    /// Only when started by hand (or by the file watcher).
    #[default]
    Manual,
    Every {
        minutes: u32,
    },
    /// Every day at `minute` minutes after local midnight.
    Daily {
        minute: u32,
    },
    /// On the given weekdays (0 = Monday ... 6 = Sunday) at `minute`.
    Weekly {
        days: Vec<u8>,
        minute: u32,
    },
}

const DAY_NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

impl Schedule {
    /// Parse `manual`, `every 30m`, `every 2h`, `daily 02:30`,
    /// `weekly mon,thu 21:00`.
    pub fn parse(s: &str) -> Result<Schedule, String> {
        let words: Vec<String> = s.split_whitespace().map(str::to_lowercase).collect();
        let w: Vec<&str> = words.iter().map(String::as_str).collect();
        let bad = || {
            format!(
                "can't read schedule '{s}'; use manual, 'every 30m', 'every 2h', \
                 'daily 02:30' or 'weekly mon,thu 21:00'"
            )
        };
        match w.as_slice() {
            ["manual"] => Ok(Schedule::Manual),
            ["every", n] => {
                let (num, unit) =
                    n.split_at(n.find(|c: char| !c.is_ascii_digit()).unwrap_or(n.len()));
                let num: u32 = num.parse().map_err(|_| bad())?;
                let minutes = match unit {
                    "m" | "min" => num,
                    "h" => num * 60,
                    _ => return Err(bad()),
                };
                if minutes == 0 {
                    return Err(bad());
                }
                Ok(Schedule::Every { minutes })
            }
            ["daily", t] => Ok(Schedule::Daily {
                minute: parse_hhmm(t).ok_or_else(bad)?,
            }),
            ["weekly", days, t] => {
                let mut d = Vec::new();
                for name in days.split(',') {
                    let i = DAY_NAMES
                        .iter()
                        .position(|n| name.starts_with(n))
                        .ok_or_else(bad)?;
                    if !d.contains(&(i as u8)) {
                        d.push(i as u8);
                    }
                }
                d.sort();
                Ok(Schedule::Weekly {
                    days: d,
                    minute: parse_hhmm(t).ok_or_else(bad)?,
                })
            }
            _ => Err(bad()),
        }
    }

    /// The most recent moment at or before `now` when the job should have
    /// started. `None` for manual jobs.
    fn latest_slot(&self, now: u64) -> Option<u64> {
        let l = Local::of(now)?;
        let since_midnight = l.hour as u64 * 3600 + l.minute as u64 * 60 + l.second as u64;
        let midnight = now.checked_sub(since_midnight)?;
        let weekday = (l.days() + 3).rem_euclid(7) as u8;
        match self {
            Schedule::Manual | Schedule::Every { .. } => None,
            Schedule::Daily { minute } => {
                let t = midnight + *minute as u64 * 60;
                Some(if t <= now { t } else { t - 86_400 })
            }
            Schedule::Weekly { days, minute } => (0..8u64).find_map(|back| {
                let wd = (weekday as i64 - back as i64).rem_euclid(7) as u8;
                let t = (midnight + *minute as u64 * 60).checked_sub(back * 86_400)?;
                (days.contains(&wd) && t <= now).then_some(t)
            }),
        }
    }

    /// Should a job that last started at `last` (Unix seconds) run now?
    pub fn is_due(&self, last: Option<u64>, now: u64) -> bool {
        match self {
            Schedule::Manual => false,
            Schedule::Every { minutes } => last.is_none_or(|l| now >= l + *minutes as u64 * 60),
            _ => match self.latest_slot(now) {
                Some(slot) => last.is_none_or(|l| l < slot),
                None => false,
            },
        }
    }
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Schedule::Manual => f.write_str("manual"),
            Schedule::Every { minutes } if minutes % 60 == 0 => {
                write!(f, "every {}h", minutes / 60)
            }
            Schedule::Every { minutes } => write!(f, "every {minutes}m"),
            Schedule::Daily { minute } => write!(f, "daily {:02}:{:02}", minute / 60, minute % 60),
            Schedule::Weekly { days, minute } => write!(
                f,
                "weekly {} {:02}:{:02}",
                days.iter()
                    .map(|&d| DAY_NAMES[d as usize % 7])
                    .collect::<Vec<_>>()
                    .join(","),
                minute / 60,
                minute % 60
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_show() {
        for s in [
            "manual",
            "every 30m",
            "every 2h",
            "daily 02:30",
            "weekly mon,thu 21:00",
        ] {
            assert_eq!(Schedule::parse(s).unwrap().to_string(), s);
        }
        assert_eq!(
            Schedule::parse("every 90min").unwrap(),
            Schedule::Every { minutes: 90 }
        );
        assert_eq!(
            Schedule::parse("Weekly Thursday,mon 9:05")
                .unwrap()
                .to_string(),
            "weekly mon,thu 09:05"
        );
        for bad in [
            "",
            "daily",
            "daily 25:00",
            "every 0m",
            "every 5x",
            "weekly xyz 10:00",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn due() {
        let now = 1_800_000_000;
        let every = Schedule::Every { minutes: 60 };
        assert!(every.is_due(None, now));
        assert!(!every.is_due(Some(now - 3599), now));
        assert!(every.is_due(Some(now - 3600), now));
        assert!(!Schedule::Manual.is_due(None, now));

        // Daily: due once per day, whatever the local time zone is.
        let l = Local::of(now).unwrap();
        let m = l.hour as u32 * 60 + l.minute as u32;
        let daily = Schedule::Daily { minute: m };
        let slot = daily.latest_slot(now).unwrap();
        assert!(slot <= now && now - slot < 60);
        assert!(daily.is_due(None, now));
        assert!(daily.is_due(Some(slot - 1), now));
        assert!(!daily.is_due(Some(slot), now));
        // An hour later it's still not due again.
        assert!(!daily.is_due(Some(slot), now + 3600));
        // A day later it is.
        assert!(daily.is_due(Some(slot), now + 86_400));

        // Weekly on today's weekday: same as daily for today.
        let wd = ((l.days() + 3).rem_euclid(7)) as u8;
        let weekly = Schedule::Weekly {
            days: vec![wd],
            minute: m,
        };
        assert_eq!(weekly.latest_slot(now), Some(slot));
        assert!(!weekly.is_due(Some(slot), now + 86_400));
        let other = Schedule::Weekly {
            days: vec![(wd + 1) % 7],
            minute: m,
        };
        assert_eq!(other.latest_slot(now), Some(slot - 6 * 86_400));
    }
}

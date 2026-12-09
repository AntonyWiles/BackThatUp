//! Unix times in the machine's local time zone, via Win32.

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// A local calendar time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Local {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl Local {
    pub fn of(unix_secs: u64) -> Option<Local> {
        // FILETIME: 100 ns ticks since 1601-01-01.
        let ticks = (unix_secs + 11_644_473_600) * 10_000_000;
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        // SAFETY: SYSTEMTIME is plain data; all-zero is a valid value.
        let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
        let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
        // SAFETY: all pointers reference live locals of the right type; a null
        // time zone means "the current one".
        let ok = unsafe {
            FileTimeToSystemTime(&ft, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
        };
        ok.then_some(Local {
            year: local.wYear,
            month: local.wMonth,
            day: local.wDay,
            hour: local.wHour,
            minute: local.wMinute,
            second: local.wSecond,
        })
    }

    /// Days since 1970-01-01 for this calendar date.
    pub fn days(&self) -> i64 {
        days_from_civil(self.year as i64, self.month as i64, self.day as i64)
    }

    /// Monday-based week number since the epoch (1970-01-01 was a Thursday).
    pub fn week(&self) -> i64 {
        (self.days() + 3).div_euclid(7)
    }
}

/// `YYYY-MM-DD HH:MM:SS` in local time.
pub fn format(unix_secs: u64) -> String {
    match Local::of(unix_secs) {
        Some(l) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            l.year, l.month, l.day, l.hour, l.minute, l.second
        ),
        None => format!("@{unix_secs}"),
    }
}

/// `DD/MM/YYYY HH:MM:SS` in local time, the way Windows shows dates. For
/// display only; names and logs use [`format`], which sorts.
pub fn date(unix_secs: u64) -> String {
    match Local::of(unix_secs) {
        Some(l) => format!(
            "{:02}/{:02}/{:04} {:02}:{:02}:{:02}",
            l.day, l.month, l.year, l.hour, l.minute, l.second
        ),
        None => format!("@{unix_secs}"),
    }
}

/// `3 hours ago`, `2 days ago`... relative to `now`.
pub fn ago(unix_secs: u64, now: u64) -> String {
    let d = now.saturating_sub(unix_secs);
    let (n, unit) = match d {
        0..60 => return "just now".into(),
        60..3600 => (d / 60, "minute"),
        3600..86400 => (d / 3600, "hour"),
        86400..2_592_000 => (d / 86400, "day"),
        2_592_000..31_536_000 => (d / 2_592_000, "month"),
        _ => (d / 31_536_000, "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// Howard Hinnant's algorithm.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2026, 11, 21), 20_778);
        // 2026-11-23 is a Monday, 2026-11-22 a Sunday.
        let l = |d| Local {
            year: 2026,
            month: 11,
            day: d,
            hour: 0,
            minute: 0,
            second: 0,
        };
        assert_eq!(l(22).week() + 1, l(23).week());
        assert_eq!(l(23).week(), l(29).week());
    }

    #[test]
    fn relative() {
        assert_eq!(ago(100, 110), "just now");
        assert_eq!(ago(0, 7200), "2 hours ago");
        assert_eq!(ago(0, 86400), "1 day ago");
    }
}

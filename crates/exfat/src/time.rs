//! exFAT timestamps: a packed local date and time to two seconds, a 10 ms
//! increment byte, and a UTC offset byte. Times here are stored as UTC with
//! the offset marked valid and set to +00:00, so Windows shows them as they
//! were on the source whatever its own time zone.

/// The UTC offset byte: offset valid (bit 7), +00:00.
pub(crate) const UTC: u8 = 0x80;

/// A packed timestamp and its 10 ms increment (0..=199).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) packed: u32,
    pub(crate) ms10: u8,
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count since 1970-01-01.
pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Pack nanoseconds since the Unix epoch (UTC). Times before 1980 clamp to
/// 1980-01-01 00:00:00, times after 2107 to 2107-12-31 23:59:59.99.
pub(crate) fn stamp(ns: i64) -> Stamp {
    let min = days_from_civil(1980, 1, 1) * 86_400;
    let max = days_from_civil(2107, 12, 31) * 86_400 + 86_399;
    let (secs, frac) = {
        let s = ns.div_euclid(1_000_000_000);
        let f = ns.rem_euclid(1_000_000_000);
        if s < min {
            (min, 0)
        } else if s > max {
            (max, 999_999_999)
        } else {
            (s, f)
        }
    };
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    let (h, mi, s) = (t / 3600, t / 60 % 60, t % 60);
    let packed = ((y - 1980) << 25) | (mo << 21) | (d << 16) | (h << 11) | (mi << 5) | (s / 2);
    Stamp { packed: packed as u32, ms10: ((s % 2) * 100 + frac / 10_000_000) as u8 }
}

/// Back to nanoseconds since the Unix epoch (for tests and checks).
#[cfg(test)]
pub(crate) fn unstamp(s: Stamp) -> i64 {
    let p = i64::from(s.packed);
    let (y, mo, d) = (1980 + (p >> 25), (p >> 21) & 0xF, (p >> 16) & 0x1F);
    let (h, mi, ds) = ((p >> 11) & 0x1F, (p >> 5) & 0x3F, p & 0x1F);
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + ds * 2;
    secs * 1_000_000_000 + i64::from(s.ms10) * 10_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_times() {
        // 2024-02-29 13:45:57.123 UTC
        let ns = 1_709_214_357_123_000_000;
        let s = stamp(ns);
        assert_eq!(s.packed >> 25, 44);
        assert_eq!((s.packed >> 21) & 0xF, 2);
        assert_eq!((s.packed >> 16) & 0x1F, 29);
        assert_eq!((s.packed >> 11) & 0x1F, 13);
        assert_eq!((s.packed >> 5) & 0x3F, 45);
        assert_eq!(s.packed & 0x1F, 28);
        assert_eq!(s.ms10, 112);
        assert_eq!(unstamp(s), 1_709_214_357_120_000_000);
    }

    #[test]
    fn clamps() {
        let lo = stamp(-5_000_000_000_000_000_000);
        assert_eq!(lo, stamp(days_from_civil(1980, 1, 1) * 86_400 * 1_000_000_000));
        assert_eq!(lo.packed, (1 << 21) | (1 << 16));
        assert_eq!(stamp(0), lo);
        let hi = stamp(i64::MAX);
        assert_eq!(hi.packed >> 25, 127);
        assert_eq!(hi.ms10, 199);
        assert_eq!((hi.packed >> 21) & 0xF, 12);
        assert_eq!((hi.packed >> 16) & 0x1F, 31);
    }

    #[test]
    fn civil_round_trip() {
        for days in (-1000..60_000).step_by(37) {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
    }
}

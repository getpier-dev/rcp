//! Clock and RFC 3339 helpers (UTC only, millisecond precision), dependency-free.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Source of "now". `Fake` reads the time from a file on every call so tests can
/// move time without restarting the runtime. The file holds RFC 3339 or epoch ms.
#[derive(Clone, Debug)]
pub enum Clock {
    System,
    Fake(PathBuf),
}

impl Clock {
    pub fn now_ms(&self) -> i64 {
        match self {
            Clock::System => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            Clock::Fake(p) => std::fs::read_to_string(p)
                .ok()
                .and_then(|s| {
                    let s = s.trim();
                    parse_time(s).or_else(|| s.parse().ok())
                })
                .unwrap_or(0),
        }
    }

    pub fn is_fake(&self) -> bool {
        matches!(self, Clock::Fake(_))
    }
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Format epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn fmt_time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let milli = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{milli:03}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// UTC instants expressible with a four-digit year.
pub(crate) const UTC_RANGE: std::ops::RangeInclusive<i64> = -62_167_219_200_000..=253_402_300_799_999;

/// Parse RFC 3339 (`Z` or `±HH:MM` offset, optional fraction) into epoch ms.
pub fn parse_time(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b't' || b[10] == b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |a: usize, z: usize| -> Option<i64> {
        b.get(a..z)?.iter().try_fold(0, |n, &digit| {
            digit.is_ascii_digit().then(|| n * 10 + i64::from(digit - b'0'))
        })
    };
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut i = 19;
    let mut frac_ms = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let digits = &s[start..i];
        if digits.is_empty() {
            return None;
        }
        let mut padded: String = digits.chars().take(3).collect();
        while padded.len() < 3 {
            padded.push('0');
        }
        frac_ms = padded.parse().ok()?;
    }
    let offset_min = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        c @ (b'+' | b'-') if b.len() == i + 6 && b[i + 3] == b':' => {
            let oh = num(i + 1, i + 3)?;
            let om = num(i + 4, i + 6)?;
            if oh > 23 || om > 59 {
                return None;
            }
            let v = oh * 60 + om;
            if *c == b'+' { v } else { -v }
        }
        _ => return None,
    };
    let days = days_from_civil(y, mo as u32, d as u32);
    if civil_from_days(days) != (y, mo as u32, d as u32) {
        return None;
    }
    let secs = days * 86_400 + h * 3600 + mi * 60 + se - offset_min * 60;
    // A leap second can only precede midnight at the end of a UTC month.
    if se == 60 && (secs.rem_euclid(86_400) != 0 || civil_from_days(secs.div_euclid(86_400)).2 != 1) {
        return None;
    }
    let ms = secs * 1000 + frac_ms;
    UTC_RANGE.contains(&ms).then_some(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_offset_overflow_beyond_four_digit_years() {
        for bad in ["9999-12-31T23:59:59-01:00", "0000-01-01T00:00:00+00:01"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn leap_seconds_require_a_utc_month_boundary() {
        assert_eq!(parse_time("2026-04-14T12:34:60Z"), None);
        assert_eq!(parse_time("2016-12-31T23:59:60+01:00"), None);
        assert_eq!(parse_time("2017-01-01T00:59:60+01:00"), Some(1_483_228_800_000));
    }

    #[test]
    fn reject_normalized_timestamps() {
        for invalid in [
            "2025-02-29T00:00:00Z", "1900-02-29T00:00:00Z", "2026-04-31T00:00:00Z",
            "2026-01-01T-1:00:00Z", "2026-01-01T12:+1:00Z", "2026-01-01T12:00:00+-1:00",
            "2026-01-01T12:00:00+24:00", "2026-01-01T12:00:00-05:60",
        ] {
            assert_eq!(parse_time(invalid), None, "{invalid}");
        }
        let instant = parse_time("2000-02-29T23:59:59.123456-01:00").unwrap();
        assert_eq!(fmt_time(instant), "2000-03-01T00:59:59.123Z");
    }

    #[test]
    fn roundtrip() {
        for ms in [0i64, 1_766_140_800_123, 951_782_400_000, -86_400_000] {
            assert_eq!(parse_time(&fmt_time(ms)), Some(ms), "{}", fmt_time(ms));
        }
        assert_eq!(fmt_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(parse_time("2026-12-19T10:00:00+05:30"), parse_time("2026-12-19T04:30:00Z"));
        assert_eq!(parse_time("nonsense"), None);
    }
}

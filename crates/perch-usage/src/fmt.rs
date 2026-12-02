//! Usage display formatting (local timezone reset text & severity levels).

use chrono::{DateTime, FixedOffset, TimeZone};

/// `"Mon 23:00"` in the given timezone for a UTC millisecond instant.
fn day_time_in<Tz: TimeZone>(utc_ms: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    DateTime::from_timestamp_millis(utc_ms)
        .unwrap_or_default()
        .with_timezone(tz)
        .format("%a %H:%M")
        .to_string()
}

/// `"in 2 h 15 min"` within a day, else `"Mon 23:00"` in the specified timezone.
pub fn reset_text_in<Tz: TimeZone>(at: Option<u64>, now_ms: u64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let Some(at) = at else {
        return String::new();
    };
    if at == 0 {
        return String::new();
    }
    let ms = (at as i128) - (now_ms as i128);
    if ms <= 0 {
        return "now".to_string();
    }
    if ms < 24 * 3_600_000 {
        let min = (ms + 59_999) / 60_000;
        let h = min / 60;
        let rem = min % 60;
        return match (h, rem) {
            (0, r) => format!("in {r} min"),
            (h, 0) => format!("in {h} h"),
            (h, r) => format!("in {h} h {r} min"),
        };
    }
    // Resets arrive as hh:59:59.9 — round to nearest minute.
    let rounded_ms = ((at.saturating_add(30_000)) / 60_000) * 60_000;
    day_time_in(rounded_ms as i64, tz)
}

/// Local UTC offset in seconds at a given Unix timestamp, via `localtime_r`.
fn local_offset_at(utc_secs: i64) -> FixedOffset {
    let t = utc_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    let secs = if ok { tm.tm_gmtoff as i32 } else { 0 };
    FixedOffset::east_opt(secs).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
}

/// `"in 2 h 15 min"` within a day, else `"Mon 23:00"` in the host's local timezone.
pub fn reset_text(at: Option<u64>, now_ms: u64) -> String {
    let offset = local_offset_at((at.unwrap_or(now_ms) / 1000) as i64);
    reset_text_in(at, now_ms, &offset)
}

/// Severity class for a usage percentage: `"crit"` (>=100), `"warn"` (>=80), else `""`.
pub fn level(percent: Option<f64>) -> &'static str {
    match percent {
        None => "",
        Some(p) if p >= 100.0 => "crit",
        Some(p) if p >= 80.0 => "warn",
        Some(_) => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Utc};

    #[test]
    fn reset_text_formats_relative_and_absolute() {
        let utc_ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis() as u64;
        let t0 = utc_ts("2026-11-13T12:00:00Z");
        assert_eq!(reset_text_in(Some(t0 + (2 * 60 + 15) * 60_000), t0, &Utc), "in 2 h 15 min");
        assert_eq!(reset_text_in(Some(t0 + 45 * 60_000 - 5000), t0, &Utc), "in 45 min");
        assert_eq!(reset_text_in(Some(t0 + 3 * 3_600_000), t0, &Utc), "in 3 h");
        assert_eq!(reset_text_in(Some(utc_ts("2026-11-16T21:59:59Z")), t0, &Utc), "Mon 22:00");
        let plus1 = FixedOffset::east_opt(3600).unwrap();
        assert_eq!(reset_text_in(Some(utc_ts("2026-11-16T21:59:59Z")), t0, &plus1), "Mon 23:00");
        assert_eq!(reset_text_in(Some(t0), t0, &Utc), "now");
        assert_eq!(reset_text_in(None, t0, &Utc), "");
    }
}

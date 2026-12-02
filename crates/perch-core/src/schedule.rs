//! Unified durable scheduling for Agent Perch (`~/.perch/schedule.json`).
//!
//! Covers one-off reminders (`perch at`), recurring messages (`perch every`),
//! recurring routine spawns (`kind: spawn`, replacing per-routine systemd timers),
//! and the default boss heartbeat.
//!
//! Storage & firing:
//! - Single source of truth: `~/.perch/schedule.json` (mode `0600`, atomic temp+rename,
//!   serialized with an `flock` on `~/.perch/schedule.lock`).
//! - Append-only fire log: `~/.perch/schedule-log.jsonl` (every fire and skip recorded).
//! - Driven by `perch-web`'s persistent background tick loop (which runs as a `Restart=always`,
//!   `WantedBy=default.target` user service with `Linger=yes`), surviving reboots, `daemon-reload`,
//!   and `perch-web` restarts without split-brain timer units.
//! - Missed one-offs are never dropped; if missed by more than the grace period (default 2 h),
//!   they are delivered with a `"LATE by <duration>: "` prefix.

use crate::fs_util::{append_jsonl, gen_id, is_running, now_ms, read_json, read_jsonl, write_json};
use crate::launch::{resume, spawn_worker, SpawnRequest};
use crate::node::kick;
use crate::paths::{expand_home, Paths};
use crate::store::{
    agent_node, is_valid_name, live_status, load_settings, open_questions, read_status, send_msg,
};
use perch_types::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

pub const DEFAULT_GRACE_SEC: u64 = 7200; // 2 hours
pub const DEFAULT_MAX_RESUME_BYTES: u64 = 70 * 1024 * 1024; // 70 MiB
const COMPLETED_ONE_OFF_RETAIN_MS: u64 = 7 * 86_400_000; // 7 days
const DASHBOARD_RECENT_MS: u64 = 86_400_000; // 24 hours
const NO_CATCHUP_WINDOW_MS: u64 = 120_000; // 2 min jitter allowance when catch_up=false

pub const BOSS_HEARTBEAT_ID: &str = "boss-heartbeat";
pub const BOSS_HEARTBEAT_CALENDAR: &str = "*-*-* 08,12,16,20:00:00";
pub const BOSS_HEARTBEAT_PROMPT: &str = "\
[heartbeat] Periodic check. Review these 5 items and stay silent to the user unless something actually needs their attention (do not call tell_user or ask_user if everything is fine):
1. Due or overdue dated items (check scheduled items via `schedule` with action \"list\").
2. Workers stuck in state \"working\" with no progress for over 3 h (check `workers` / `peek`).
3. Failed or stalled background jobs.
4. Review items waiting over 24 h.
5. Failed schedule fires (`perch schedule log` or `schedule` with action \"list\").
Take routine corrective action yourself where appropriate; involve the user only if something needs their decision, approval, or attention.";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleFile {
    #[serde(default = "file_version")]
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<ScheduleEntry>,
}

fn file_version() -> u32 {
    1
}

impl Default for ScheduleFile {
    fn default() -> Self {
        Self { version: 1, entries: Vec::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleLogRecord {
    pub ts: u64,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub kind: ScheduleKind,
    pub target: String,
    pub scheduled_for: u64,
    pub ok: bool,
    #[serde(default)]
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_ms: Option<u64>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Local time helpers (libc::localtime_r / libc::mktime; zero extra crates)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDt {
    pub year: i32,
    pub month: u32, // 1..=12
    pub day: u32,   // 1..=31
    pub hour: u32,  // 0..=23
    pub min: u32,   // 0..=59
    pub sec: u32,   // 0..=59
    pub wday: u32,  // 0=Mon .. 6=Sun
}

pub fn to_local(ms: u64) -> LocalDt {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes into our stack-allocated `tm`.
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        return LocalDt { year: 1970, month: 1, day: 1, hour: 0, min: 0, sec: 0, wday: 3 };
    }
    let wday = ((tm.tm_wday + 6) % 7) as u32; // libc Sun=0 -> Mon=0..Sun=6
    LocalDt {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        min: tm.tm_min as u32,
        sec: tm.tm_sec.clamp(0, 59) as u32,
        wday,
    }
}

pub fn from_local(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<u64> {
    if !(1970..=2200).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || min > 59
        || sec > 59
    {
        return None;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = (month - 1) as i32;
    tm.tm_mday = day as i32;
    tm.tm_hour = hour as i32;
    tm.tm_min = min as i32;
    tm.tm_sec = sec as i32;
    tm.tm_isdst = -1; // let libc determine DST for this local wall time
    // SAFETY: mktime reads/normalizes our stack-allocated `tm`.
    let t = unsafe { libc::mktime(&mut tm) };
    if t < 0 {
        None
    } else {
        Some((t as u64).saturating_mul(1000))
    }
}

pub fn fmt_local(ms: u64) -> String {
    let dt = to_local(ms);
    let wd = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][dt.wday as usize];
    format!(
        "{wd} {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        dt.year, dt.month, dt.day, dt.hour, dt.min, dt.sec
    )
}

pub fn fmt_local_iso(ms: u64) -> String {
    let dt = to_local(ms);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.year, dt.month, dt.day, dt.hour, dt.min, dt.sec
    )
}

pub fn fmt_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    let rem_s = secs % 60;
    if mins < 60 {
        if rem_s == 0 { format!("{mins}m") } else { format!("{mins}m{rem_s:02}s") }
    } else {
        let hrs = mins / 60;
        let rem_m = mins % 60;
        if hrs < 24 {
            if rem_m == 0 { format!("{hrs}h") } else { format!("{hrs}h{rem_m:02}m") }
        } else {
            let days = hrs / 24;
            let rem_h = hrs % 24;
            if rem_h == 0 { format!("{days}d") } else { format!("{days}d{rem_h}h") }
        }
    }
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap(y) { 29 } else { 28 },
        _ => 0,
    }
}

/// Day of week for civil date `(y, m, d)`: 0=Mon .. 6=Sun (Sakamoto's algorithm).
fn weekday_of(y: i32, m: u32, d: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if m < 3 { y - 1 } else { y };
    let sun0 = (y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + d as i32).rem_euclid(7);
    ((sun0 + 6) % 7) as u32
}

fn add_days(y: i32, m: u32, d: u32, mut add: u32) -> (i32, u32, u32) {
    let (mut y, mut m, mut d) = (y, m, d);
    while add > 0 {
        let dim = days_in_month(y, m);
        if d + add <= dim {
            d += add;
            break;
        }
        add -= dim - d + 1;
        d = 1;
        m += 1;
        if m > 12 {
            m = 1;
            y += 1;
        }
    }
    (y, m, d)
}

// ---------------------------------------------------------------------------
// One-off `<when>` parser
// ---------------------------------------------------------------------------

fn parse_hms(s: &str) -> Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return Err(format!("invalid time {s:?} (expected HH:MM or HH:MM:SS)"));
    }
    let h: u32 = parts[0].parse().map_err(|_| format!("invalid hour in {s:?}"))?;
    let m: u32 = parts[1].parse().map_err(|_| format!("invalid minute in {s:?}"))?;
    let sec: u32 = if parts.len() == 3 {
        parts[2].parse().map_err(|_| format!("invalid second in {s:?}"))?
    } else {
        0
    };
    if h > 23 || m > 59 || sec > 59 {
        return Err(format!("time out of range: {s:?}"));
    }
    Ok((h, m, sec))
}

fn parse_ymd(s: &str) -> Result<(i32, u32, u32), String> {
    let parts: Vec<&str> = s.trim().split('-').collect();
    if parts.len() != 3 {
        return Err(format!("invalid date {s:?} (expected YYYY-MM-DD)"));
    }
    let y: i32 = parts[0].parse().map_err(|_| format!("invalid year in {s:?}"))?;
    let m: u32 = parts[1].parse().map_err(|_| format!("invalid month in {s:?}"))?;
    let d: u32 = parts[2].parse().map_err(|_| format!("invalid day in {s:?}"))?;
    if !(1970..=2200).contains(&y) || !(1..=12).contains(&m) || !(1..=days_in_month(y, m)).contains(&d) {
        return Err(format!("date out of range: {s:?}"));
    }
    Ok((y, m, d))
}

/// Parse a relative offset like `+2h`, `+30m`, `+1h30m`, `+45s`, `+2d`.
fn parse_relative(spec: &str) -> Result<u64, String> {
    let mut rest = spec.trim();
    if let Some(r) = rest.strip_prefix('+') {
        rest = r;
    }
    if rest.is_empty() {
        return Err("empty relative offset".into());
    }
    let mut total_secs: u64 = 0;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start || i >= bytes.len() {
            return Err(format!("invalid relative offset {spec:?} (use e.g. +30s, +15m, +2h, +1h30m, +2d)"));
        }
        let n: u64 = rest[start..i].parse().map_err(|_| format!("invalid number in {spec:?}"))?;
        let u_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = rest[u_start..i].to_ascii_lowercase();
        let mult: u64 = match unit.as_str() {
            "s" | "sec" | "secs" => 1,
            "m" | "min" | "mins" => 60,
            "h" | "hr" | "hrs" => 3600,
            "d" | "day" | "days" => 86_400,
            "w" | "wk" | "wks" => 7 * 86_400,
            _ => return Err(format!("unknown duration unit {unit:?} in {spec:?}")),
        };
        total_secs = total_secs
            .checked_add(n.checked_mul(mult).ok_or("duration overflow")?)
            .ok_or("duration overflow")?;
    }
    if total_secs == 0 {
        return Err("relative offset must be > 0".into());
    }
    Ok(total_secs.saturating_mul(1000))
}

/// Parse a one-off `<when>` specification into a Unix millisecond timestamp.
///
/// Accepts:
/// - relative offsets: `"+30s"`, `"+15m"`, `"+2h"`, `"+1h30m"`, `"+2d"`
/// - bare local time: `"08:15"`, `"08:15:30"` (today if still ahead, else tomorrow)
/// - day keyword + local time: `"today 08:15"`, `"tomorrow 08:15"`
/// - ISO local time: `"2026-12-01T08:15"`, `"2026-12-01 08:15:00"`
/// - RFC 3339 with offset / Z: `"2026-12-01T08:15:00+01:00"`, `"2026-12-01T07:15:00Z"`
pub fn parse_when(spec: &str, now_ms: u64) -> Result<u64, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("empty schedule time".into());
    }
    if s.starts_with('+') {
        let delta = parse_relative(s)?;
        return Ok(now_ms.saturating_add(delta));
    }
    // RFC 3339 (with Z or ±HH:MM)
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        let ms = dt.timestamp_millis();
        if ms < 0 {
            return Err("timestamp before 1970".into());
        }
        return Ok(ms as u64);
    }
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("tomorrow ") {
        let (h, m, sec) = parse_hms(rest)?;
        let cur = to_local(now_ms);
        let (y, mo, d) = add_days(cur.year, cur.month, cur.day, 1);
        return from_local(y, mo, d, h, m, sec).ok_or_else(|| format!("invalid local time: {s:?}"));
    }
    if let Some(rest) = lower.strip_prefix("today ") {
        let (h, m, sec) = parse_hms(rest)?;
        let cur = to_local(now_ms);
        let ts = from_local(cur.year, cur.month, cur.day, h, m, sec)
            .ok_or_else(|| format!("invalid local time: {s:?}"))?;
        if ts <= now_ms {
            return Err(format!("{s:?} is already in the past"));
        }
        return Ok(ts);
    }
    // Bare HH:MM[:SS] -> today if strictly in the future, else tomorrow
    if !s.contains('-') && !s.contains(' ') && !s.contains('T') && s.contains(':') {
        let (h, m, sec) = parse_hms(s)?;
        let cur = to_local(now_ms);
        let today = from_local(cur.year, cur.month, cur.day, h, m, sec)
            .ok_or_else(|| format!("invalid local time: {s:?}"))?;
        if today > now_ms {
            return Ok(today);
        }
        let (y, mo, d) = add_days(cur.year, cur.month, cur.day, 1);
        return from_local(y, mo, d, h, m, sec).ok_or_else(|| format!("invalid local time: {s:?}"));
    }
    // ISO local datetime: YYYY-MM-DD[T ]HH:MM[:SS]
    let split = s.find(['T', 't', ' ']);
    if let Some(idx) = split {
        let (date_part, time_part) = (&s[..idx], s[idx + 1..].trim());
        let (y, mo, d) = parse_ymd(date_part)?;
        let (h, m, sec) = parse_hms(time_part)?;
        return from_local(y, mo, d, h, m, sec).ok_or_else(|| format!("invalid local time: {s:?}"));
    }
    Err(format!(
        "unrecognized time {s:?}; expected ISO local time, \"08:15\", \"tomorrow 08:15\", or \"+2h\""
    ))
}

// ---------------------------------------------------------------------------
// Systemd `OnCalendar` parser & next-occurrence calculator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldSet {
    /// Sorted, deduplicated allowed values.
    vals: Vec<u32>,
}

impl FieldSet {
    fn from_values(mut vals: Vec<u32>) -> Result<Self, String> {
        if vals.is_empty() {
            return Err("empty calendar field".into());
        }
        vals.sort_unstable();
        vals.dedup();
        Ok(Self { vals })
    }

    fn min(&self) -> u32 {
        self.vals[0]
    }

    fn next_ge(&self, v: u32) -> Option<u32> {
        let idx = self.vals.partition_point(|&x| x < v);
        self.vals.get(idx).copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CalendarItem {
    /// Allowed weekdays (0=Mon .. 6=Sun); `None` means any weekday.
    weekdays: Option<[bool; 7]>,
    /// Allowed years; `None` means any year (`*`).
    years: Option<FieldSet>,
    months: FieldSet,
    days: FieldSet,
    hours: FieldSet,
    mins: FieldSet,
    secs: FieldSet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarSpec {
    items: Vec<CalendarItem>,
}

fn parse_weekday_name(s: &str) -> Option<u32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "mon" | "monday" => Some(0),
        "tue" | "tuesday" => Some(1),
        "wed" | "wednesday" => Some(2),
        "thu" | "thursday" => Some(3),
        "fri" | "friday" => Some(4),
        "sat" | "saturday" => Some(5),
        "sun" | "sunday" => Some(6),
        _ => None,
    }
}

fn parse_weekdays(token: &str) -> Result<Option<[bool; 7]>, String> {
    let mut allowed = [false; 7];
    let mut any = false;
    for part in token.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty weekday in {token:?}"));
        }
        if let Some((a, b)) = part.split_once("..") {
            let d1 = parse_weekday_name(a).ok_or_else(|| format!("unknown weekday {a:?}"))?;
            let d2 = parse_weekday_name(b).ok_or_else(|| format!("unknown weekday {b:?}"))?;
            let mut cur = d1;
            loop {
                allowed[cur as usize] = true;
                any = true;
                if cur == d2 {
                    break;
                }
                cur = (cur + 1) % 7;
            }
        } else {
            let d = parse_weekday_name(part).ok_or_else(|| format!("unknown weekday {part:?}"))?;
            allowed[d as usize] = true;
            any = true;
        }
    }
    if any { Ok(Some(allowed)) } else { Err(format!("invalid weekday spec {token:?}")) }
}

fn looks_like_weekday_token(token: &str) -> bool {
    token
        .split(',')
        .all(|p| {
            let p = p.trim();
            if let Some((a, b)) = p.split_once("..") {
                parse_weekday_name(a).is_some() && parse_weekday_name(b).is_some()
            } else {
                parse_weekday_name(p).is_some()
            }
        })
}

fn parse_field_set(token: &str, min: u32, max: u32) -> Result<FieldSet, String> {
    let mut vals = Vec::new();
    for raw in token.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            return Err(format!("empty item in calendar field {token:?}"));
        }
        let (range_str, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u32 = s.parse().map_err(|_| format!("invalid step {s:?} in {token:?}"))?;
                if step == 0 {
                    return Err(format!("zero step in {token:?}"));
                }
                (r.trim(), Some(step))
            }
            None => (part, None),
        };
        if range_str == "*" {
            let st = step.unwrap_or(1);
            let mut v = min;
            while v <= max {
                vals.push(v);
                v = v.saturating_add(st);
            }
        } else if let Some((a, b)) = range_str.split_once("..") {
            let start: u32 = a.trim().parse().map_err(|_| format!("invalid range start {a:?}"))?;
            let end: u32 = b.trim().parse().map_err(|_| format!("invalid range end {b:?}"))?;
            if start < min || end > max || start > end {
                return Err(format!("range {start}..{end} out of bounds ({min}..={max})"));
            }
            let st = step.unwrap_or(1);
            let mut v = start;
            while v <= end {
                vals.push(v);
                v = v.saturating_add(st);
            }
        } else {
            let start: u32 = range_str.parse().map_err(|_| format!("invalid value {range_str:?} in {token:?}"))?;
            if start < min || start > max {
                return Err(format!("value {start} out of bounds ({min}..={max})"));
            }
            if let Some(st) = step {
                let mut v = start;
                while v <= max {
                    vals.push(v);
                    v = v.saturating_add(st);
                }
            } else {
                vals.push(start);
            }
        }
    }
    FieldSet::from_values(vals)
}

fn parse_year_field(token: &str) -> Result<Option<FieldSet>, String> {
    if token.trim() == "*" {
        return Ok(None);
    }
    Ok(Some(parse_field_set(token, 1970, 2200)?))
}

fn parse_single_calendar(raw: &str) -> Result<CalendarItem, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty OnCalendar expression".into());
    }
    let normalized = match trimmed.to_ascii_lowercase().as_str() {
        "minutely" => "*-*-* *:*:00",
        "hourly" => "*-*-* *:00:00",
        "daily" => "*-*-* 00:00:00",
        "weekly" => "Mon *-*-* 00:00:00",
        "monthly" => "*-*-01 00:00:00",
        "quarterly" => "*-01,04,07,10-01 00:00:00",
        "semiannually" | "semi-annually" => "*-01,07-01 00:00:00",
        "yearly" | "annually" => "*-01-01 00:00:00",
        _ => trimmed,
    };

    let mut tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 3 {
        return Err(format!("invalid OnCalendar spec {raw:?}"));
    }

    let weekdays = if looks_like_weekday_token(tokens[0]) {
        let wd = parse_weekdays(tokens.remove(0))?;
        if tokens.is_empty() {
            // Bare weekday (e.g. "Mon") means 00:00:00 on that weekday
            tokens.push("*-*-*");
            tokens.push("00:00:00");
        }
        wd
    } else {
        None
    };

    let (date_tok, time_tok) = match tokens.as_slice() {
        [only] if only.contains(':') => ("*-*-*", *only),
        [only] if only.contains('-') => (*only, "00:00:00"),
        [d, t] if d.contains('-') && t.contains(':') => (*d, *t),
        _ => return Err(format!("invalid OnCalendar spec {raw:?}")),
    };

    let dparts: Vec<&str> = date_tok.split('-').collect();
    let (y_tok, m_tok, day_tok) = match dparts.as_slice() {
        [y, m, d] => (*y, *m, *d),
        [m, d] => ("*", *m, *d),
        _ => return Err(format!("invalid date part {date_tok:?} in OnCalendar spec {raw:?}")),
    };
    let years = parse_year_field(y_tok)?;
    let months = parse_field_set(m_tok, 1, 12)?;
    let days = parse_field_set(day_tok, 1, 31)?;

    let tparts: Vec<&str> = time_tok.split(':').collect();
    let (h_tok, min_tok, s_tok) = match tparts.as_slice() {
        [h, m] => (*h, *m, "00"),
        [h, m, s] => (*h, *m, *s),
        _ => return Err(format!("invalid time part {time_tok:?} in OnCalendar spec {raw:?}")),
    };
    let hours = parse_field_set(h_tok, 0, 23)?;
    let mins = parse_field_set(min_tok, 0, 59)?;
    let secs = parse_field_set(s_tok, 0, 59)?;

    Ok(CalendarItem { weekdays, years, months, days, hours, mins, secs })
}

/// Parse a systemd `OnCalendar` expression (supports multiple specs separated by `;`).
pub fn parse_on_calendar(spec: &str) -> Result<CalendarSpec, String> {
    let parts: Vec<&str> = spec.split(';').map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Err("empty OnCalendar spec".into());
    }
    let mut items = Vec::with_capacity(parts.len());
    for p in parts {
        items.push(parse_single_calendar(p)?);
    }
    Ok(CalendarSpec { items })
}

fn next_item_occurrence(item: &CalendarItem, after_ms: u64) -> Option<u64> {
    let start_sec = (after_ms / 1000).saturating_add(1);
    let mut dt = to_local(start_sec * 1000);
    let max_year = (dt.year + 10).min(2200);

    let mut y = dt.year;
    let mut mo = dt.month;
    let mut d = dt.day;
    let mut h = dt.hour;
    let mut mi = dt.min;
    let mut s = dt.sec;

    loop {
        if y > max_year {
            return None;
        }
        // 1. Year
        if let Some(ref ys) = item.years {
            match ys.next_ge(y as u32) {
                Some(ny) if (ny as i32) <= max_year => {
                    if ny as i32 != y {
                        y = ny as i32;
                        mo = item.months.min();
                        d = item.days.min();
                        h = item.hours.min();
                        mi = item.mins.min();
                        s = item.secs.min();
                    }
                }
                _ => return None,
            }
        }
        // 2. Month
        match item.months.next_ge(mo) {
            Some(nmo) => {
                if nmo != mo {
                    mo = nmo;
                    d = item.days.min();
                    h = item.hours.min();
                    mi = item.mins.min();
                    s = item.secs.min();
                }
            }
            None => {
                y += 1;
                mo = item.months.min();
                d = item.days.min();
                h = item.hours.min();
                mi = item.mins.min();
                s = item.secs.min();
                continue;
            }
        }
        // 3. Day + weekday
        let dim = days_in_month(y, mo);
        let mut day_found = None;
        let mut cand = d;
        while let Some(nd) = item.days.next_ge(cand) {
            if nd > dim {
                break;
            }
            if let Some(wds) = item.weekdays
                && !wds[weekday_of(y, mo, nd) as usize]
            {
                cand = nd + 1;
                continue;
            }
            day_found = Some(nd);
            break;
        }
        match day_found {
            Some(nd) => {
                if nd != d {
                    d = nd;
                    h = item.hours.min();
                    mi = item.mins.min();
                    s = item.secs.min();
                }
            }
            None => {
                if mo == 12 {
                    y += 1;
                    mo = 1;
                } else {
                    mo += 1;
                }
                d = item.days.min();
                h = item.hours.min();
                mi = item.mins.min();
                s = item.secs.min();
                continue;
            }
        }
        // 4. Hour
        match item.hours.next_ge(h) {
            Some(nh) => {
                if nh != h {
                    h = nh;
                    mi = item.mins.min();
                    s = item.secs.min();
                }
            }
            None => {
                let (ny, nmo, nd) = add_days(y, mo, d, 1);
                y = ny;
                mo = nmo;
                d = nd;
                h = item.hours.min();
                mi = item.mins.min();
                s = item.secs.min();
                continue;
            }
        }
        // 5. Minute
        match item.mins.next_ge(mi) {
            Some(nmi) => {
                if nmi != mi {
                    mi = nmi;
                    s = item.secs.min();
                }
            }
            None => {
                h += 1;
                if h > 23 {
                    let (ny, nmo, nd) = add_days(y, mo, d, 1);
                    y = ny;
                    mo = nmo;
                    d = nd;
                    h = item.hours.min();
                }
                mi = item.mins.min();
                s = item.secs.min();
                continue;
            }
        }
        // 6. Second
        match item.secs.next_ge(s) {
            Some(ns) => {
                s = ns;
            }
            None => {
                mi += 1;
                if mi > 59 {
                    mi = item.mins.min();
                    h += 1;
                    if h > 23 {
                        let (ny, nmo, nd) = add_days(y, mo, d, 1);
                        y = ny;
                        mo = nmo;
                        d = nd;
                        h = item.hours.min();
                    }
                }
                s = item.secs.min();
                continue;
            }
        }

        let ts = from_local(y, mo, d, h, mi, s)?;
        if ts > after_ms {
            return Some(ts);
        }
        // DST fall-back or collision: step past this second
        dt = to_local(ts + 1000);
        y = dt.year;
        mo = dt.month;
        d = dt.day;
        h = dt.hour;
        mi = dt.min;
        s = dt.sec;
    }
}

/// Compute the earliest occurrence strictly after `after_ms`.
pub fn next_occurrence(spec: &CalendarSpec, after_ms: u64) -> Option<u64> {
    spec.items.iter().filter_map(|i| next_item_occurrence(i, after_ms)).min()
}

// ---------------------------------------------------------------------------
// File-locked persistence (`schedule.json` + `schedule.lock` + `schedule-log.jsonl`)
// ---------------------------------------------------------------------------

struct ScheduleLock(File);

impl ScheduleLock {
    fn acquire(paths: &Paths) -> Result<Self, String> {
        fs::create_dir_all(&paths.root).map_err(|e| format!("create perch root: {e}"))?;
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(paths.schedule_lock())
            .map_err(|e| format!("open schedule.lock: {e}"))?;
        // SAFETY: f is a valid open file descriptor.
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(format!("flock schedule.lock: {}", std::io::Error::last_os_error()));
        }
        Ok(Self(f))
    }
}

impl Drop for ScheduleLock {
    fn drop(&mut self) {
        // SAFETY: fd is live until self.0 drops.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn load_unlocked(paths: &Paths) -> ScheduleFile {
    read_json::<ScheduleFile>(&paths.schedule()).unwrap_or_default()
}

fn save_unlocked(paths: &Paths, file: &ScheduleFile) -> Result<(), String> {
    write_json(&paths.schedule(), file).map_err(|e| format!("write schedule.json: {e}"))?;
    let _ = fs::set_permissions(paths.schedule(), fs::Permissions::from_mode(0o600));
    Ok(())
}

fn append_log(paths: &Paths, rec: &ScheduleLogRecord) {
    let _ = append_jsonl(&paths.schedule_log(), rec);
    let _ = fs::set_permissions(paths.schedule_log(), fs::Permissions::from_mode(0o600));
}

pub fn load_file(paths: &Paths) -> ScheduleFile {
    let Ok(_lock) = ScheduleLock::acquire(paths) else {
        return load_unlocked(paths);
    };
    load_unlocked(paths)
}

pub fn read_log(paths: &Paths, limit: usize) -> Vec<ScheduleLogRecord> {
    read_jsonl::<ScheduleLogRecord>(&paths.schedule_log(), Some(limit))
}

fn prune_old_completed(file: &mut ScheduleFile, now: u64) {
    file.entries.retain(|e| {
        if e.enabled || e.every.is_some() {
            return true;
        }
        // Keep failed one-offs until manually removed; keep successful one-offs for 7 days.
        match &e.last_fire {
            Some(lf) if !lf.ok => true,
            Some(lf) => now.saturating_sub(lf.at) <= COMPLETED_ONE_OFF_RETAIN_MS,
            None => now.saturating_sub(e.created_at) <= COMPLETED_ONE_OFF_RETAIN_MS,
        }
    });
}

fn sort_entries(entries: &mut [ScheduleEntry]) {
    entries.sort_by(|a, b| {
        let key = |e: &ScheduleEntry| -> (u8, u64) {
            if e.enabled {
                (0, e.next_fire.unwrap_or(u64::MAX))
            } else if e.last_fire.as_ref().is_some_and(|f| !f.ok) {
                (1, u64::MAX.saturating_sub(e.last_fire.as_ref().map(|f| f.at).unwrap_or(0)))
            } else {
                (2, u64::MAX.saturating_sub(e.last_fire.as_ref().map(|f| f.at).unwrap_or(e.created_at)))
            }
        };
        key(a).cmp(&key(b)).then_with(|| a.id.cmp(&b.id))
    });
}

/// Compute up to `count` upcoming fire timestamps (Unix ms) for an entry.
pub fn upcoming_fires(entry: &ScheduleEntry, now: u64, count: usize) -> Vec<u64> {
    if !entry.enabled || count == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count);
    if let Some(first) = entry.next_fire {
        out.push(first);
    }
    if let Some(spec) = entry.every.as_deref()
        && let Ok(cal) = parse_on_calendar(spec)
    {
        let mut cursor = out.last().copied().unwrap_or(now);
        while out.len() < count {
            let Some(next) = next_occurrence(&cal, cursor.saturating_add(1000)) else {
                break;
            };
            if out.last().copied() == Some(next) {
                break;
            }
            out.push(next);
            cursor = next;
        }
    }
    out
}

/// Entries visible on the dashboard: all enabled entries, any failed entries, and successful
/// completed one-offs from the last 24 h.
pub fn list_for_dashboard(paths: &Paths, now: u64) -> Vec<ScheduleEntry> {
    let mut entries = load_unlocked(paths).entries;
    entries.retain(|e| {
        e.enabled
            || e.last_fire.as_ref().is_some_and(|f| !f.ok || now.saturating_sub(f.at) <= DASHBOARD_RECENT_MS)
    });
    sort_entries(&mut entries);
    for e in &mut entries {
        e.next_runs = upcoming_fires(e, now, 3);
    }
    entries
}

pub fn list_entries(paths: &Paths, include_completed: bool) -> Vec<ScheduleEntry> {
    let mut entries = load_file(paths).entries;
    if !include_completed {
        entries.retain(|e| e.enabled || e.last_fire.as_ref().is_some_and(|f| !f.ok));
    }
    sort_entries(&mut entries);
    entries
}

fn validate_target(target: &str, kind: ScheduleKind) -> Result<String, String> {
    let t = target.trim();
    if kind == ScheduleKind::Spawn {
        if !is_valid_name(t) || t == BOSS {
            return Err("spawn target/routine name must be lowercase letters, digits and dashes, and not 'boss'".into());
        }
    } else if t != BOSS && !is_valid_name(t) {
        return Err("target must be 'boss' or a valid worker name (lowercase letters, digits and dashes)".into());
    }
    Ok(t.to_string())
}

fn new_id() -> String {
    gen_id("sch-")
}

#[allow(clippy::too_many_arguments)]
pub fn add_one_off(
    paths: &Paths,
    when_spec: &str,
    target: &str,
    message: &str,
    label: Option<String>,
    grace_sec: Option<u64>,
    created_by: &str,
    now: u64,
) -> Result<ScheduleEntry, String> {
    let target = validate_target(target, ScheduleKind::Message)?;
    let msg = message.trim();
    if msg.is_empty() {
        return Err("message must not be empty".into());
    }
    let at = parse_when(when_spec, now)?;
    let entry = ScheduleEntry {
        id: new_id(),
        label: label.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        kind: ScheduleKind::Message,
        target,
        message: msg.to_string(),
        at: Some(at),
        every: None,
        next_fire: Some(at),
        next_runs: Vec::new(),
        enabled: true,
        catch_up: true,
        grace_sec,
        created_by: created_by.to_string(),
        created_at: now,
        spawn: None,
        last_fire: None,
        fire_count: 0,
    };
    upsert_entry(paths, entry.clone(), now)?;
    Ok(entry)
}

#[allow(clippy::too_many_arguments)]
pub fn add_recurring(
    paths: &Paths,
    every_spec: &str,
    target: &str,
    message: &str,
    label: Option<String>,
    catch_up: bool,
    grace_sec: Option<u64>,
    created_by: &str,
    now: u64,
) -> Result<ScheduleEntry, String> {
    let target = validate_target(target, ScheduleKind::Message)?;
    let msg = message.trim();
    if msg.is_empty() {
        return Err("message must not be empty".into());
    }
    let cal = parse_on_calendar(every_spec)?;
    let next = next_occurrence(&cal, now)
        .ok_or_else(|| format!("OnCalendar spec {every_spec:?} has no upcoming occurrence"))?;
    let entry = ScheduleEntry {
        id: new_id(),
        label: label.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        kind: ScheduleKind::Message,
        target,
        message: msg.to_string(),
        at: None,
        every: Some(every_spec.trim().to_string()),
        next_fire: Some(next),
        next_runs: Vec::new(),
        enabled: true,
        catch_up,
        grace_sec,
        created_by: created_by.to_string(),
        created_at: now,
        spawn: None,
        last_fire: None,
        fire_count: 0,
    };
    upsert_entry(paths, entry.clone(), now)?;
    Ok(entry)
}

#[allow(clippy::too_many_arguments)]
pub fn add_spawn(
    paths: &Paths,
    every_spec: &str,
    target: &str,
    spawn: ScheduleSpawn,
    description: &str,
    label: Option<String>,
    catch_up: bool,
    created_by: &str,
    now: u64,
) -> Result<ScheduleEntry, String> {
    let target = validate_target(target, ScheduleKind::Spawn)?;
    if spawn.brief.trim().is_empty() {
        return Err("spawn entry requires a brief path".into());
    }
    if let Some(ref id) = spawn.identity {
        let parsed = id.parse::<Identity>()?;
        crate::identity::resolve_profile(paths, &parsed)?;
    }
    if let Some(ref qh) = spawn.quiet_hours
        && !qh.trim().is_empty()
    {
        parse_quiet_hours(qh)?;
    }
    let cal = parse_on_calendar(every_spec)?;
    let next = next_occurrence(&cal, now)
        .ok_or_else(|| format!("OnCalendar spec {every_spec:?} has no upcoming occurrence"))?;
    let entry = ScheduleEntry {
        id: new_id(),
        label: label.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        kind: ScheduleKind::Spawn,
        target,
        message: description.trim().to_string(),
        at: None,
        every: Some(every_spec.trim().to_string()),
        next_fire: Some(next),
        next_runs: Vec::new(),
        enabled: true,
        catch_up,
        grace_sec: None,
        created_by: created_by.to_string(),
        created_at: now,
        spawn: Some(spawn),
        last_fire: None,
        fire_count: 0,
    };
    upsert_entry(paths, entry.clone(), now)?;
    Ok(entry)
}

pub fn upsert_entry(paths: &Paths, entry: ScheduleEntry, now: u64) -> Result<(), String> {
    let _lock = ScheduleLock::acquire(paths)?;
    let mut file = load_unlocked(paths);
    if let Some(slot) = file.entries.iter_mut().find(|e| e.id == entry.id) {
        *slot = entry;
    } else {
        file.entries.push(entry);
    }
    prune_old_completed(&mut file, now);
    sort_entries(&mut file.entries);
    save_unlocked(paths, &file)
}

/// Remove a schedule entry by ID (or exact unique label). If `only_target` is `Some(agent)`,
/// refuses removing entries belonging to another target.
pub fn remove_entry(paths: &Paths, id_or_label: &str, only_target: Option<&str>) -> Result<ScheduleEntry, String> {
    let key = id_or_label.trim();
    if key.is_empty() {
        return Err("missing schedule id".into());
    }
    let _lock = ScheduleLock::acquire(paths)?;
    let mut file = load_unlocked(paths);
    let idx = file
        .entries
        .iter()
        .position(|e| e.id == key)
        .or_else(|| {
            let matches: Vec<usize> = file
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.label.as_deref() == Some(key))
                .map(|(i, _)| i)
                .collect();
            (matches.len() == 1).then(|| matches[0])
        })
        .ok_or_else(|| format!("no schedule entry {key:?}"))?;
    if let Some(agent) = only_target
        && file.entries[idx].target != agent
    {
        return Err(format!("worker `{agent}` cannot cancel another target's schedule entry `{key}`"));
    }
    let removed = file.entries.remove(idx);
    save_unlocked(paths, &file)?;
    Ok(removed)
}

/// Build the default boss heartbeat entry (08:00, 12:00, 16:00, 20:00 local).
pub fn boss_heartbeat_entry(now: u64) -> Result<ScheduleEntry, String> {
    let cal = parse_on_calendar(BOSS_HEARTBEAT_CALENDAR)?;
    let next = next_occurrence(&cal, now).ok_or("no next occurrence for boss heartbeat")?;
    Ok(ScheduleEntry {
        id: BOSS_HEARTBEAT_ID.into(),
        label: Some("Boss heartbeat".into()),
        kind: ScheduleKind::Message,
        target: BOSS.into(),
        message: BOSS_HEARTBEAT_PROMPT.into(),
        at: None,
        every: Some(BOSS_HEARTBEAT_CALENDAR.into()),
        next_fire: Some(next),
        next_runs: Vec::new(),
        enabled: true,
        catch_up: true,
        grace_sec: None,
        created_by: "perch".into(),
        created_at: now,
        spawn: None,
        last_fire: None,
        fire_count: 0,
    })
}

/// Install the default boss heartbeat if no `boss-heartbeat` entry exists yet.
pub fn ensure_boss_heartbeat(paths: &Paths, now: u64) -> Result<bool, String> {
    let _lock = ScheduleLock::acquire(paths)?;
    let mut file = load_unlocked(paths);
    if file.entries.iter().any(|e| e.id == BOSS_HEARTBEAT_ID) {
        return Ok(false);
    }
    file.entries.push(boss_heartbeat_entry(now)?);
    sort_entries(&mut file.entries);
    save_unlocked(paths, &file)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Delivery & firing
// ---------------------------------------------------------------------------

fn grace_ms_for(paths: &Paths, entry: &ScheduleEntry) -> u64 {
    if let Ok(v) = std::env::var("PERCH_SCHEDULE_GRACE_SEC")
        && let Ok(s) = v.trim().parse::<u64>()
    {
        return s.saturating_mul(1000);
    }
    let secs = entry
        .grace_sec
        .or_else(|| load_settings(paths).schedule_grace_sec)
        .unwrap_or(DEFAULT_GRACE_SEC);
    secs.saturating_mul(1000)
}

fn max_resume_bytes() -> u64 {
    std::env::var("PERCH_SCHEDULE_MAX_RESUME_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_RESUME_BYTES)
}

/// Largest session `.jsonl` file belonging to `agent` (checks both `status.session_file`
/// and `agents/<agent>/session/*.jsonl`).
pub fn session_jsonl_bytes(paths: &Paths, agent: &str) -> u64 {
    let mut max_sz: u64 = 0;
    if let Some(st) = read_status(paths, agent)
        && let Some(sf) = st.session_file
        && let Ok(m) = fs::metadata(&sf)
    {
        max_sz = max_sz.max(m.len());
    }
    if let Ok(rd) = fs::read_dir(paths.session_dir(agent)) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && let Ok(m) = fs::metadata(&p)
            {
                max_sz = max_sz.max(m.len());
            }
        }
    }
    max_sz
}

fn notify_boss_failure(paths: &Paths, text: String) {
    let _ = send_msg(paths, BOSS, Msg::new("schedule", MsgKind::Notice, text));
}

fn preview(s: &str, max: usize) -> String {
    let clean: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = clean.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() { format!("{head}…") } else { head }
}

fn deliver_message(paths: &Paths, entry: &ScheduleEntry, scheduled_for: u64, now: u64) -> ScheduleFireResult {
    let late_ms = now.saturating_sub(scheduled_for);
    let grace = grace_ms_for(paths, entry);
    let is_late = late_ms > grace;
    let body = if is_late {
        format!("LATE by {}: {}", fmt_duration(late_ms), entry.message)
    } else {
        entry.message.clone()
    };

    let target = &entry.target;
    let node = agent_node(paths, target);
    let st = live_status(paths, target);
    let exists = target == BOSS
        || st.is_some()
        || paths.run_script(target).exists()
        || node.is_some();
    if !exists {
        let err = format!("target agent `{target}` does not exist");
        notify_boss_failure(
            paths,
            format!(
                "Scheduled message {} for `{target}` failed: {err}. Message: \"{}\"",
                entry.id,
                preview(&entry.message, 120)
            ),
        );
        return ScheduleFireResult {
            at: now,
            scheduled_for,
            ok: false,
            skipped: false,
            late_ms: (late_ms > 0).then_some(late_ms),
            detail: format!("{err}; notified boss"),
            spawned: None,
            msg_id: None,
        };
    }

    let state = st.as_ref().map(|s| s.state);

    // Offline node worker: queue in local mirror inbox; nodes.rs relays when node returns.
    if state == Some(State::Offline) {
        return match send_msg(paths, target, Msg::new("schedule", MsgKind::Notify, body)) {
            Ok(m) => ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: true,
                skipped: false,
                late_ms: is_late.then_some(late_ms),
                detail: format!(
                    "queued for offline node {}",
                    node.as_deref().unwrap_or("?")
                ),
                spawned: None,
                msg_id: Some(m.id),
            },
            Err(e) => {
                notify_boss_failure(
                    paths,
                    format!("Scheduled message {} for offline `{target}` failed to queue: {e}", entry.id),
                );
                ScheduleFireResult {
                    at: now,
                    scheduled_for,
                    ok: false,
                    skipped: false,
                    late_ms: is_late.then_some(late_ms),
                    detail: format!("queue error: {e}"),
                    spawned: None,
                    msg_id: None,
                }
            }
        };
    }

    // Stopped or dead agent: check 70 MiB session limit, resume first, then deliver.
    let mut resumed = false;
    if matches!(state, Some(State::Stopped | State::Dead))
        || (state.is_none() && target != BOSS && paths.run_script(target).exists())
    {
        let sz = session_jsonl_bytes(paths, target);
        let limit = max_resume_bytes();
        if sz > limit {
            let mb = sz as f64 / (1024.0 * 1024.0);
            let lim_mb = limit as f64 / (1024.0 * 1024.0);
            let detail = format!(
                "cannot resume `{target}`: session jsonl is {mb:.1} MB (> {lim_mb:.0} MB limit); notified boss"
            );
            notify_boss_failure(
                paths,
                format!(
                    "Scheduled message {} for `{target}` could not resume `{target}` (session jsonl is {mb:.1} MB, over {lim_mb:.0} MB limit). Message: \"{}\"",
                    entry.id,
                    preview(&entry.message, 160)
                ),
            );
            return ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: false,
                skipped: false,
                late_ms: is_late.then_some(late_ms),
                detail,
                spawned: None,
                msg_id: None,
            };
        }
        let r = resume(paths, target);
        if !r.ok {
            let why = r.error.unwrap_or_else(|| "resume failed".into());
            // If a remote node happens to be unreachable right now, queue message and warn boss.
            if node.is_some() {
                let _ = send_msg(paths, target, Msg::new("schedule", MsgKind::Notify, body));
            }
            if target != BOSS {
                notify_boss_failure(
                    paths,
                    format!(
                        "Scheduled message {} for `{target}` failed to resume `{target}`: {why}. Message: \"{}\"",
                        entry.id,
                        preview(&entry.message, 160)
                    ),
                );
            }
            return ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: false,
                skipped: false,
                late_ms: is_late.then_some(late_ms),
                detail: format!("resume failed: {why}; notified boss"),
                spawned: None,
                msg_id: None,
            };
        }
        resumed = true;
    }

    match send_msg(paths, target, Msg::new("schedule", MsgKind::Notify, body)) {
        Ok(m) => {
            if let Some(ref n) = node {
                let _ = kick(paths, n);
            }
            let status_note = if resumed {
                "resumed and delivered"
            } else if state == Some(State::Idle) {
                "delivered (woke idle)"
            } else if state == Some(State::Working) {
                "delivered (busy)"
            } else {
                "delivered"
            };
            let detail = if is_late {
                format!("{status_note} (LATE by {})", fmt_duration(late_ms))
            } else {
                status_note.into()
            };
            ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: true,
                skipped: false,
                late_ms: is_late.then_some(late_ms),
                detail,
                spawned: None,
                msg_id: Some(m.id),
            }
        }
        Err(e) => {
            if target != BOSS {
                notify_boss_failure(
                    paths,
                    format!("Scheduled message {} for `{target}` failed to deliver: {e}", entry.id),
                );
            }
            ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: false,
                skipped: false,
                late_ms: is_late.then_some(late_ms),
                detail: format!("deliver error: {e}"),
                spawned: None,
                msg_id: None,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Routine spawn execution (parity with perch-routine)
// ---------------------------------------------------------------------------

fn parse_quiet_hours(spec: &str) -> Result<((u32, u32), (u32, u32)), String> {
    let (a, b) = spec
        .trim()
        .split_once('-')
        .ok_or_else(|| format!("invalid quiet_hours {spec:?}; expected HH:MM-HH:MM"))?;
    let (h1, m1, _) = parse_hms(a)?;
    let (h2, m2, _) = parse_hms(b)?;
    Ok(((h1, m1), (h2, m2)))
}

pub fn in_quiet_hours(spec: &str, now: u64) -> bool {
    let Ok(((h1, m1), (h2, m2))) = parse_quiet_hours(spec) else {
        return false;
    };
    let dt = to_local(now);
    let cur = dt.hour * 60 + dt.min;
    let start = h1 * 60 + m1;
    let end = h2 * 60 + m2;
    if start <= end {
        cur >= start && cur < end
    } else {
        cur >= start || cur < end
    }
}

fn gpu_quiet_lock_path() -> PathBuf {
    if let Ok(p) = std::env::var("PERCH_GPU_QUIET_LOCK")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::user_home().join(".local/state"));
    base.join("agent-job").join("gpu-quiet.lock")
}

fn routine_runs(paths: &Paths, name: &str) -> Vec<(String, PathBuf, Option<Status>)> {
    let Ok(rd) = fs::read_dir(paths.agents()) else {
        return Vec::new();
    };
    let prefix = format!("{name}-");
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let n = entry.file_name().to_string_lossy().into_owned();
        if n.starts_with(&prefix) {
            let st = read_status(paths, &n);
            out.push((n, p, st));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn active_routine_run(paths: &Paths, name: &str) -> Option<String> {
    for (run_name, _, st) in routine_runs(paths, name) {
        let Some(st) = st else { continue };
        let live = if agent_node(paths, &run_name).is_some() {
            live_status(paths, &run_name).map(|s| s.state).unwrap_or(st.state)
        } else if matches!(st.state, State::Stopped | State::Dead) || is_running(st.pid, st.started) {
            st.state
        } else {
            State::Dead
        };
        if matches!(live, State::Working | State::Idle | State::Asking | State::Done) {
            return Some(format!("{run_name} ({})", live.as_str()));
        }
    }
    None
}

fn prune_routine_runs(paths: &Paths, name: &str, keep_runs: usize) -> Vec<String> {
    let qworkers: HashSet<String> = open_questions(paths)
        .into_iter()
        .filter_map(|q| q.worker)
        .collect();
    let mut stopped: Vec<(String, PathBuf, u64)> = routine_runs(paths, name)
        .into_iter()
        .filter_map(|(n, p, st)| {
            let st = st?;
            if st.state == State::Stopped && !qworkers.contains(&n) {
                Some((n, p, st.updated))
            } else {
                None
            }
        })
        .collect();
    stopped.sort_by_key(|a| std::cmp::Reverse(a.2));
    let mut removed = Vec::new();
    for (n, p, _) in stopped.into_iter().skip(keep_runs.max(1)) {
        if fs::remove_dir_all(&p).is_ok() {
            removed.push(n);
        }
    }
    removed
}

fn pick_routine_run_name(paths: &Paths, name: &str, now: u64) -> Result<String, String> {
    let dt = to_local(now);
    let base = format!("{name}-{:02}{:02}-{:02}{:02}", dt.month, dt.day, dt.hour, dt.min);
    if !paths.agent(&base).exists() {
        return Ok(base);
    }
    let cand = format!("{base}-s{:02}", dt.sec);
    if !paths.agent(&cand).exists() {
        return Ok(cand);
    }
    for i in 2..100 {
        let c = format!("{cand}-{i}");
        if !paths.agent(&c).exists() {
            return Ok(c);
        }
    }
    Err(format!("could not pick unique run name for {base}"))
}

fn fire_spawn(paths: &Paths, entry: &ScheduleEntry, scheduled_for: u64, now: u64, force: bool) -> ScheduleFireResult {
    let Some(ref sp) = entry.spawn else {
        return ScheduleFireResult {
            at: now,
            scheduled_for,
            ok: false,
            skipped: false,
            late_ms: None,
            detail: "missing spawn configuration".into(),
            spawned: None,
            msg_id: None,
        };
    };
    if !force {
        if sp.gpu && gpu_quiet_lock_path().exists() {
            return ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: true,
                skipped: true,
                late_ms: None,
                detail: "skipped: gpu-quiet.lock active".into(),
                spawned: None,
                msg_id: None,
            };
        }
        if let Some(ref qh) = sp.quiet_hours
            && !qh.trim().is_empty()
            && in_quiet_hours(qh, now)
        {
            return ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: true,
                skipped: true,
                late_ms: None,
                detail: format!("skipped: inside quiet hours ({qh})"),
                spawned: None,
                msg_id: None,
            };
        }
        if let Some(active) = active_routine_run(paths, &entry.target) {
            return ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: true,
                skipped: true,
                late_ms: None,
                detail: format!("skipped: previous run still active ({active})"),
                spawned: None,
                msg_id: None,
            };
        }
    }

    let keep = sp.keep_runs.unwrap_or(14) as usize;
    let _ = prune_routine_runs(paths, &entry.target, keep);

    let run_name = match pick_routine_run_name(paths, &entry.target, now) {
        Ok(n) => n,
        Err(e) => {
            notify_boss_failure(paths, format!("Scheduled routine `{}` failed: {e}", entry.target));
            return ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: false,
                skipped: false,
                late_ms: None,
                detail: e,
                spawned: None,
                msg_id: None,
            };
        }
    };

    let brief_path = expand_home(&sp.brief);
    let brief_body = match fs::read_to_string(&brief_path) {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("read brief {}: {e}", brief_path.display());
            notify_boss_failure(paths, format!("Scheduled routine `{}` failed: {msg}", entry.target));
            return ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: false,
                skipped: false,
                late_ms: None,
                detail: msg,
                spawned: None,
                msg_id: None,
            };
        }
    };

    let brief = format!(
        "<!-- perch-routine={} run={} started={} -->\n\n{}",
        entry.target,
        run_name,
        fmt_local_iso(now),
        brief_body
    );
    let req = SpawnRequest {
        name: run_name.clone(),
        brief,
        model: sp.model.clone(),
        thinking: sp.thinking.clone(),
        node: sp.node.clone(),
        identity: sp.identity.clone(),
        paths: Vec::new(),
        routine: true,
    };
    match spawn_worker(paths, &req, None) {
        Ok(_) => ScheduleFireResult {
            at: now,
            scheduled_for,
            ok: true,
            skipped: false,
            late_ms: None,
            detail: format!("spawned {run_name}"),
            spawned: Some(run_name),
            msg_id: None,
        },
        Err(e) => {
            notify_boss_failure(
                paths,
                format!("Scheduled routine `{}` ({}) failed to spawn: {e}", entry.target, entry.id),
            );
            ScheduleFireResult {
                at: now,
                scheduled_for,
                ok: false,
                skipped: false,
                late_ms: None,
                detail: format!("spawn failed: {e}"),
                spawned: None,
                msg_id: None,
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FireEvent {
    pub entry_id: String,
    pub target: String,
    pub kind: ScheduleKind,
    pub result: ScheduleFireResult,
}

fn record_result(paths: &Paths, entry_id: &str, label: Option<String>, kind: ScheduleKind, target: String, result: &ScheduleFireResult, now: u64) {
    append_log(
        paths,
        &ScheduleLogRecord {
            ts: result.at,
            id: entry_id.to_string(),
            label,
            kind,
            target,
            scheduled_for: result.scheduled_for,
            ok: result.ok,
            skipped: result.skipped,
            late_ms: result.late_ms,
            detail: result.detail.clone(),
            spawned: result.spawned.clone(),
            msg_id: result.msg_id.clone(),
        },
    );
    if let Ok(_lock) = ScheduleLock::acquire(paths) {
        let mut file = load_unlocked(paths);
        if let Some(e) = file.entries.iter_mut().find(|e| e.id == entry_id) {
            e.last_fire = Some(result.clone());
            if !result.skipped {
                e.fire_count = e.fire_count.saturating_add(1);
            }
        }
        prune_old_completed(&mut file, now);
        let _ = save_unlocked(paths, &file);
    }
}

/// Check `~/.perch/schedule.json` for any entries due at or before `now` and fire them.
/// Claims due entries atomically under `schedule.lock` before firing so concurrent ticks
/// or restarts never double-fire.
pub fn tick(paths: &Paths, now: u64) -> Vec<FireEvent> {
    let mut due: Vec<(ScheduleEntry, u64)> = Vec::new();
    let mut skipped_events: Vec<FireEvent> = Vec::new();

    {
        let Ok(_lock) = ScheduleLock::acquire(paths) else {
            return Vec::new();
        };
        let mut file = load_unlocked(paths);
        let mut dirty = false;

        for e in &mut file.entries {
            if !e.enabled {
                continue;
            }
            let Some(scheduled_for) = e.next_fire else {
                continue;
            };
            if scheduled_for > now {
                continue;
            }
            dirty = true;
            let late_ms = now.saturating_sub(scheduled_for);
            if let Some(ref every) = e.every {
                e.next_fire = parse_on_calendar(every)
                    .ok()
                    .and_then(|c| next_occurrence(&c, now));
                if !e.catch_up && late_ms > NO_CATCHUP_WINDOW_MS {
                    let res = ScheduleFireResult {
                        at: now,
                        scheduled_for,
                        ok: true,
                        skipped: true,
                        late_ms: Some(late_ms),
                        detail: format!("missed by {} (catch_up=false)", fmt_duration(late_ms)),
                        spawned: None,
                        msg_id: None,
                    };
                    e.last_fire = Some(res.clone());
                    append_log(
                        paths,
                        &ScheduleLogRecord {
                            ts: now,
                            id: e.id.clone(),
                            label: e.label.clone(),
                            kind: e.kind,
                            target: e.target.clone(),
                            scheduled_for,
                            ok: true,
                            skipped: true,
                            late_ms: Some(late_ms),
                            detail: res.detail.clone(),
                            spawned: None,
                            msg_id: None,
                        },
                    );
                    skipped_events.push(FireEvent {
                        entry_id: e.id.clone(),
                        target: e.target.clone(),
                        kind: e.kind,
                        result: res,
                    });
                    continue;
                }
            } else {
                // One-off: disable immediately so it never fires twice.
                e.enabled = false;
                e.next_fire = None;
            }
            due.push((e.clone(), scheduled_for));
        }

        if dirty {
            sort_entries(&mut file.entries);
            let _ = save_unlocked(paths, &file);
        }
    }

    let mut events = skipped_events;
    for (entry, scheduled_for) in due {
        let res = match entry.kind {
            ScheduleKind::Message => deliver_message(paths, &entry, scheduled_for, now),
            ScheduleKind::Spawn => fire_spawn(paths, &entry, scheduled_for, now, false),
        };
        record_result(paths, &entry.id, entry.label.clone(), entry.kind, entry.target.clone(), &res, now);
        events.push(FireEvent {
            entry_id: entry.id,
            target: entry.target,
            kind: entry.kind,
            result: res,
        });
    }
    events
}

/// Fire a specific schedule entry immediately (manual trigger / dry-run / testing).
/// Does not alter a recurring entry's `next_fire` schedule; disables a one-off if fired.
pub fn run_now(paths: &Paths, id_or_label: &str, force: bool, now: u64) -> Result<FireEvent, String> {
    let key = id_or_label.trim();
    let entry = {
        let _lock = ScheduleLock::acquire(paths)?;
        let mut file = load_unlocked(paths);
        let idx = file
            .entries
            .iter()
            .position(|e| e.id == key)
            .or_else(|| {
                let m: Vec<usize> = file
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.label.as_deref() == Some(key))
                    .map(|(i, _)| i)
                    .collect();
                (m.len() == 1).then(|| m[0])
            })
            .ok_or_else(|| format!("no schedule entry {key:?}"))?;
        let e = file.entries[idx].clone();
        if e.every.is_none() {
            file.entries[idx].enabled = false;
            file.entries[idx].next_fire = None;
            let _ = save_unlocked(paths, &file);
        }
        e
    };
    let res = match entry.kind {
        ScheduleKind::Message => deliver_message(paths, &entry, now, now),
        ScheduleKind::Spawn => fire_spawn(paths, &entry, now, now, force),
    };
    record_result(paths, &entry.id, entry.label.clone(), entry.kind, entry.target.clone(), &res, now);
    Ok(FireEvent {
        entry_id: entry.id,
        target: entry.target,
        kind: entry.kind,
        result: res,
    })
}

// ---------------------------------------------------------------------------
// Remote node broker queue + orchestrator sync helpers
// ---------------------------------------------------------------------------

pub fn is_node_host(paths: &Paths) -> bool {
    std::env::var("PERCH_NODE").ok().as_deref() == Some("1")
        || paths.node_dir().join("sshd_config").exists()
}

pub fn node_write_mirror(paths: &Paths, entries: &[ScheduleEntry]) {
    let _ = write_json(&paths.schedule_mirror(), &entries);
    let _ = fs::set_permissions(paths.schedule_mirror(), fs::Permissions::from_mode(0o600));
}

pub fn node_pending_ops(paths: &Paths) -> Vec<(PathBuf, ScheduleOp)> {
    let dir = paths.schedule_ops_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|p| read_json::<ScheduleOp>(&p).map(|op| (p, op)))
        .collect()
}

pub fn node_drain_acked(paths: &Paths, ack: &HashSet<String>) -> Vec<ScheduleOp> {
    let mut remaining = Vec::new();
    for (path, op) in node_pending_ops(paths) {
        if ack.contains(op.op_id()) {
            let _ = fs::remove_file(&path);
        } else {
            remaining.push(op);
        }
    }
    remaining
}

fn write_node_op(paths: &Paths, op: &ScheduleOp) -> Result<(), String> {
    let dir = paths.schedule_ops_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("create schedule-ops: {e}"))?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let fname = format!("{:016}-{}.json", now_ms(), op.op_id());
    let path = dir.join(fname);
    write_json(&path, op).map_err(|e| format!("write schedule op: {e}"))?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// Worker-scoped schedule create on a remote node (validates spec locally, queues op for sync).
pub fn node_queue_create(
    paths: &Paths,
    agent: &str,
    at_spec: Option<&str>,
    every_spec: Option<&str>,
    message: &str,
    label: Option<String>,
    now: u64,
) -> Result<ScheduleEntry, String> {
    let target = validate_target(agent, ScheduleKind::Message)?;
    if target == BOSS {
        return Err("workers may only schedule themselves".into());
    }
    let msg = message.trim();
    if msg.is_empty() {
        return Err("message must not be empty".into());
    }
    let (at, every, next_fire) = match (at_spec, every_spec) {
        (Some(w), None) => {
            let ts = parse_when(w, now)?;
            (Some(ts), None, Some(ts))
        }
        (None, Some(ev)) => {
            let cal = parse_on_calendar(ev)?;
            let next = next_occurrence(&cal, now)
                .ok_or_else(|| format!("OnCalendar spec {ev:?} has no upcoming occurrence"))?;
            (None, Some(ev.trim().to_string()), Some(next))
        }
        _ => return Err("provide exactly one of `at` or `every`".into()),
    };
    let entry = ScheduleEntry {
        id: new_id(),
        label: label.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        kind: ScheduleKind::Message,
        target: target.clone(),
        message: msg.to_string(),
        at,
        every,
        next_fire,
        next_runs: Vec::new(),
        enabled: true,
        catch_up: true,
        grace_sec: None,
        created_by: target.clone(),
        created_at: now,
        spawn: None,
        last_fire: None,
        fire_count: 0,
    };
    let op = ScheduleOp::Create {
        op_id: gen_id("sop-"),
        agent: target,
        entry: entry.clone(),
    };
    write_node_op(paths, &op)?;
    Ok(entry)
}

/// Worker-scoped list on a remote node: mirror pushed by orchestrator + un-acked local ops.
pub fn node_list_for_agent(paths: &Paths, agent: &str) -> Vec<ScheduleEntry> {
    let mut entries: Vec<ScheduleEntry> = read_json::<Vec<ScheduleEntry>>(&paths.schedule_mirror())
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.target == agent)
        .collect();
    for (_, op) in node_pending_ops(paths) {
        if op.agent() != agent {
            continue;
        }
        match op {
            ScheduleOp::Create { entry, .. } => {
                if !entries.iter().any(|e| e.id == entry.id) {
                    entries.push(entry);
                }
            }
            ScheduleOp::Cancel { id, .. } => {
                entries.retain(|e| e.id != id && e.label.as_deref() != Some(id.as_str()));
            }
        }
    }
    entries.retain(|e| e.enabled || e.last_fire.as_ref().is_some_and(|f| !f.ok));
    sort_entries(&mut entries);
    entries
}

/// Worker-scoped cancel on a remote node: verifies entry belongs to `agent` before queueing.
pub fn node_queue_cancel(paths: &Paths, agent: &str, id_or_label: &str) -> Result<String, String> {
    let key = id_or_label.trim();
    let mine = node_list_for_agent(paths, agent);
    let found = mine
        .iter()
        .find(|e| e.id == key || e.label.as_deref() == Some(key))
        .ok_or_else(|| format!("no schedule entry {key:?} for `{agent}`"))?;
    let id = found.id.clone();
    let op = ScheduleOp::Cancel {
        op_id: gen_id("sop-"),
        agent: agent.to_string(),
        id: id.clone(),
    };
    write_node_op(paths, &op)?;
    Ok(id)
}

/// Orchestrator-side handler for a `ScheduleOp` relayed from a remote node during `nodes::cycle`.
/// Strictly validates that `agent` belongs to `node_agents`, is not `boss`, and is `Message`-only.
pub fn apply_node_op(paths: &Paths, op: ScheduleOp, node_agents: &[String], now: u64) -> Result<(), String> {
    let agent = op.agent().to_string();
    if agent == BOSS || !is_valid_name(&agent) || !node_agents.iter().any(|a| a == &agent) {
        return Err(format!("rejected node schedule op for unauthorized agent `{agent}`"));
    }
    match op {
        ScheduleOp::Create { mut entry, .. } => {
            if entry.kind != ScheduleKind::Message || entry.spawn.is_some() {
                return Err("node workers may only create message schedules".into());
            }
            if !entry.id.starts_with("sch-") || entry.id.len() > 64 {
                entry.id = new_id();
            }
            entry.target = agent.clone();
            entry.created_by = agent;
            if let Some(ref ev) = entry.every {
                let cal = parse_on_calendar(ev)?;
                if entry.next_fire.is_none() {
                    entry.next_fire = next_occurrence(&cal, now);
                }
            } else if let Some(at) = entry.at {
                entry.next_fire = Some(at);
            } else {
                return Err("node schedule op missing at/every".into());
            }
            upsert_entry(paths, entry, now)
        }
        ScheduleOp::Cancel { id, .. } => {
            let _ = remove_entry(paths, &id, Some(&agent));
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Human formatting for CLI & tools
// ---------------------------------------------------------------------------

pub fn format_entry_summary(e: &ScheduleEntry, now: u64) -> String {
    let kind = match e.kind {
        ScheduleKind::Message => "msg",
        ScheduleKind::Spawn => "spawn",
    };
    let when = match e.next_fire {
        Some(t) if t > now => format!("{} (in {})", fmt_local(t), fmt_duration(t - now)),
        Some(t) => format!("{} (overdue {})", fmt_local(t), fmt_duration(now - t)),
        None => "(done)".into(),
    };
    let spec = e.every.as_deref().unwrap_or("once");
    let label = e
        .label
        .as_deref()
        .map(|l| format!("[{l}] "))
        .unwrap_or_default();
    let body = match e.kind {
        ScheduleKind::Message => preview(&e.message, 72),
        ScheduleKind::Spawn => {
            let sp = e.spawn.as_ref();
            let node = sp.and_then(|s| s.node.as_deref()).unwrap_or("local");
            let id = sp.and_then(|s| s.identity.as_deref()).unwrap_or("none");
            let brief = sp.map(|s| s.brief.as_str()).unwrap_or("?");
            format!("brief={brief} node={node} id={id}")
        }
    };
    let last = match &e.last_fire {
        Some(f) => {
            let sym = if f.skipped { "skip" } else if f.ok { "ok" } else { "FAIL" };
            format!(" | last: {sym} {} ({})", fmt_local(f.at), f.detail)
        }
        None => String::new(),
    };
    format!("{}  {:<18}  {:<5}  {}  [{}]  {}{}{}", e.id, e.target, kind, when, spec, label, body, last)
}

pub fn format_list(entries: &[ScheduleEntry], now: u64) -> String {
    if entries.is_empty() {
        return "(no scheduled entries)".into();
    }
    entries
        .iter()
        .map(|e| format_entry_summary(e, now))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Brokered worker-scoped command handler used by both `jobd` and unsandboxed `worker.rs`.
/// `args` starts after `"schedule"`: e.g. `["list"]`, `["cancel", id]`, `["create", at, every, label, message]`.
pub fn execute_worker_op(paths: &Paths, agent: &str, args: &[String], now: u64) -> Result<String, String> {
    if !is_valid_name(agent) || agent == BOSS {
        return Err("invalid worker name".into());
    }
    let sub = args.first().map(String::as_str).unwrap_or("");
    let on_node = is_node_host(paths);
    match sub {
        "list" => {
            let entries = if on_node {
                node_list_for_agent(paths, agent)
            } else {
                list_entries(paths, false)
                    .into_iter()
                    .filter(|e| e.target == agent)
                    .collect()
            };
            Ok(format_list(&entries, now))
        }
        "cancel" => {
            let id = args.get(1).map(String::as_str).unwrap_or("").trim();
            if id.is_empty() {
                return Err("cancel requires `id`".into());
            }
            if on_node {
                let removed = node_queue_cancel(paths, agent, id)?;
                Ok(format!("Cancelled {removed} (syncing to orchestrator)."))
            } else {
                let removed = remove_entry(paths, id, Some(agent))?;
                Ok(format!("Cancelled {} ({}).", removed.id, preview(&removed.message, 60)))
            }
        }
        "create" => {
            if args.len() != 5 {
                return Err("invalid schedule create arguments".into());
            }
            let at = (!args[1].is_empty()).then_some(args[1].as_str());
            let every = (!args[2].is_empty()).then_some(args[2].as_str());
            let label = (!args[3].is_empty()).then(|| args[3].clone());
            let message = &args[4];
            let entry = if on_node {
                node_queue_create(paths, agent, at, every, message, label, now)?
            } else {
                match (at, every) {
                    (Some(w), None) => add_one_off(paths, w, agent, message, label, None, agent, now)?,
                    (None, Some(ev)) => add_recurring(paths, ev, agent, message, label, true, None, agent, now)?,
                    _ => return Err("provide exactly one of `at` or `every`".into()),
                }
            };
            let next = entry.next_fire.map(fmt_local).unwrap_or_else(|| "?".into());
            let suffix = if on_node { " (syncing to orchestrator)" } else { "" };
            Ok(format!("Scheduled {} for {} at {next}{suffix}.", entry.id, entry.target))
        }
        _ => Err(format!("unsupported schedule subcommand {sub:?}")),
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_util::write_json;
    use tempfile::tempdir;

    #[test]
    fn parse_when_handles_relative_bare_tomorrow_and_iso() {
        // 2026-11-30 20:30:00 local
        let now = from_local(2026, 11, 30, 20, 30, 0).unwrap();
        assert_eq!(parse_when("+30s", now).unwrap(), now + 30_000);
        assert_eq!(parse_when("+15m", now).unwrap(), now + 15 * 60_000);
        assert_eq!(parse_when("+2h", now).unwrap(), now + 2 * 3_600_000);
        assert_eq!(parse_when("+1h30m", now).unwrap(), now + 90 * 60_000);
        assert_eq!(parse_when("+2d", now).unwrap(), now + 2 * 86_400_000);

        // Bare time still ahead today -> today
        assert_eq!(parse_when("21:45", now).unwrap(), from_local(2026, 11, 30, 21, 45, 0).unwrap());
        // Bare time already passed today -> rolls to tomorrow
        assert_eq!(parse_when("08:15", now).unwrap(), from_local(2026, 12, 1, 8, 15, 0).unwrap());
        // Explicit tomorrow
        assert_eq!(parse_when("tomorrow 08:15", now).unwrap(), from_local(2026, 12, 1, 8, 15, 0).unwrap());
        assert_eq!(parse_when("tomorrow 22:00:30", now).unwrap(), from_local(2026, 12, 1, 22, 0, 30).unwrap());
        // Explicit today in the past -> error
        assert!(parse_when("today 08:15", now).is_err());
        // ISO local
        assert_eq!(parse_when("2026-12-01T08:15", now).unwrap(), from_local(2026, 12, 1, 8, 15, 0).unwrap());
        assert_eq!(parse_when("2026-12-01 08:15:30", now).unwrap(), from_local(2026, 12, 1, 8, 15, 30).unwrap());
        // RFC 3339 UTC
        assert_eq!(parse_when("2026-12-01T07:15:00Z", now).unwrap(), 1_796_109_300_000);
        // Bad inputs
        assert!(parse_when("", now).is_err());
        assert!(parse_when("+0m", now).is_err());
        assert!(parse_when("25:00", now).is_err());
        assert!(parse_when("nonsense", now).is_err());
    }

    #[test]
    fn on_calendar_parser_and_next_occurrence() {
        // Mon 2026-11-30 20:30:00 local
        let now = from_local(2026, 11, 30, 20, 30, 0).unwrap();

        // Boss heartbeat: 08,12,16,20:00:00 -> next is Tue 2026-12-01 08:00:00
        let hb = parse_on_calendar(BOSS_HEARTBEAT_CALENDAR).unwrap();
        assert_eq!(next_occurrence(&hb, now), from_local(2026, 12, 1, 8, 0, 0));

        // Same day earlier: 11:00 -> next is 12:00
        let t11 = from_local(2026, 12, 1, 11, 0, 0).unwrap();
        assert_eq!(next_occurrence(&hb, t11), from_local(2026, 12, 1, 12, 0, 0));

        // routine schedule both forms: comma list and semicolon multi-spec
        let sc1 = parse_on_calendar("*-*-* 08,17:30:00").unwrap();
        let sc2 = parse_on_calendar("*-*-* 08:30:00; *-*-* 17:30:00").unwrap();
        assert_eq!(next_occurrence(&sc1, now), from_local(2026, 12, 1, 8, 30, 0));
        assert_eq!(next_occurrence(&sc2, now), from_local(2026, 12, 1, 8, 30, 0));
        let t09 = from_local(2026, 12, 1, 9, 0, 0).unwrap();
        assert_eq!(next_occurrence(&sc1, t09), from_local(2026, 12, 1, 17, 30, 0));
        assert_eq!(next_occurrence(&sc2, t09), from_local(2026, 12, 1, 17, 30, 0));

        // Personal mail check: 07:45 and 18:30
        let pm = parse_on_calendar("*-*-* 07:45:00; *-*-* 18:30:00").unwrap();
        assert_eq!(next_occurrence(&pm, now), from_local(2026, 12, 1, 7, 45, 0));
        assert_eq!(next_occurrence(&pm, from_local(2026, 12, 1, 8, 0, 0).unwrap()), from_local(2026, 12, 1, 18, 30, 0));

        // Weekdays Mon..Fri from Fri 18:00 -> Mon 09:00
        let wd = parse_on_calendar("Mon..Fri *-*-* 09:00:00").unwrap();
        let fri = from_local(2026, 12, 4, 18, 0, 0).unwrap(); // 2026-12-04 is Friday
        assert_eq!(next_occurrence(&wd, fri), from_local(2026, 12, 7, 9, 0, 0));

        // Step syntax: *:0/15
        let q15 = parse_on_calendar("*:0/15").unwrap();
        assert_eq!(next_occurrence(&q15, from_local(2026, 12, 1, 10, 15, 0).unwrap()), from_local(2026, 12, 1, 10, 30, 0));

        // Shorthands
        let daily = parse_on_calendar("daily").unwrap();
        assert_eq!(next_occurrence(&daily, now), from_local(2026, 12, 1, 0, 0, 0));
        let hourly = parse_on_calendar("hourly").unwrap();
        assert_eq!(next_occurrence(&hourly, now), from_local(2026, 11, 30, 21, 0, 0));

        // Invalid specs
        assert!(parse_on_calendar("").is_err());
        assert!(parse_on_calendar("not-a-spec").is_err());
        assert!(parse_on_calendar("*-*-* 25:00:00").is_err());
    }

    #[test]
    fn persistence_roundtrip_and_missed_one_off_late_prefix() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        // Seed a live-looking boss status (current pid) so deliver doesn't try tmux resume.
        let now_real = crate::fs_util::now_ms();
        let boss_st = Status {
            name: BOSS.into(),
            role: Role::Boss,
            state: State::Idle,
            headline: "ready".into(),
            milestones: vec![],
            completed: 0,
            started: now_real,
            updated: now_real,
            heartbeat: now_real,
            pid: std::process::id(),
            tmux: None,
            model: None,
            thinking: None,
            cost: 0.0,
            tokens: 0,
            context: None,
            ctx_tokens: None,
            ctx_window: None,
            ctx_limit: None,
            compacted: None,
            activity: vec![],
            activity_at: 0,
            pending: vec![],
            session_file: None,
            error: None,
            signal: None,
            tool: None,
            caps: None,
            where_dir: None,
            node: None,
            identity: None,
            offline: None,
            routine: None,
            archived: None,
            mail: None,
            background: None,
            subagent_cost: None,
        };
        write_json(&paths.status(BOSS), &boss_st).unwrap();
        assert_eq!(live_status(&paths, BOSS).unwrap().state, State::Idle);

        let t0 = from_local(2026, 12, 1, 8, 0, 0).unwrap();
        let e1 = add_one_off(&paths, "+10m", BOSS, "on-time msg", Some("ontime".into()), None, "cli", t0).unwrap();
        let e2 = add_one_off(&paths, "+10m", BOSS, "very late msg", Some("late".into()), Some(3600), "cli", t0).unwrap();

        // Persist check: reloading from disk sees both
        assert_eq!(list_entries(&paths, false).len(), 2);
        assert_eq!(fs::metadata(paths.schedule()).unwrap().permissions().mode() & 0o777, 0o600);

        // Fire e1 right on time (t0 + 10m + 5s)
        let t_ontime = t0 + 605_000;
        // Remove e2 temporarily or test with different timestamps: e2 is also at t0+10m, so let's add e3 for late test
        remove_entry(&paths, &e2.id, None).unwrap();
        let evs = tick(&paths, t_ontime);
        assert_eq!(evs.len(), 1);
        assert!(evs[0].result.ok);
        assert!(evs[0].result.late_ms.is_none());

        // Check delivered message text has no LATE prefix
        let inbox = crate::store::message_files(&paths.inbox(BOSS));
        assert_eq!(inbox.len(), 1);
        let msg1: Msg = read_json(&paths.inbox(BOSS).join(&inbox[0])).unwrap();
        assert_eq!(msg1.text, "on-time msg");
        assert_eq!(msg1.kind, MsgKind::Notify);
        fs::remove_file(paths.inbox(BOSS).join(&inbox[0])).unwrap();

        // Now add a one-off with 2h grace (default) and tick 3h15m after its scheduled time
        let e_late = add_one_off(&paths, "+1m", BOSS, "check investor batch", None, None, "cli", t0).unwrap();
        let due = e_late.next_fire.unwrap();
        let t_late = due + (3 * 3600 + 15 * 60) * 1000;
        let evs2 = tick(&paths, t_late);
        assert_eq!(evs2.len(), 1);
        assert!(evs2[0].result.ok);
        assert!(evs2[0].result.late_ms.is_some());
        let inbox2 = crate::store::message_files(&paths.inbox(BOSS));
        assert_eq!(inbox2.len(), 1);
        let msg2: Msg = read_json(&paths.inbox(BOSS).join(&inbox2[0])).unwrap();
        assert!(msg2.text.starts_with("LATE by 3h15m: "), "got: {}", msg2.text);
        assert!(msg2.text.contains("check investor batch"));

        // Second tick must NOT double-fire
        assert!(tick(&paths, t_late + 1000).is_empty());

        // Fire log recorded both
        let log = read_log(&paths, 10);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].id, e1.id);
        assert_eq!(log[1].id, e_late.id);
    }

    #[test]
    fn oversized_session_refuses_resume_and_notifies_boss() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let sess_dir = paths.session_dir("bigw");
        fs::create_dir_all(&sess_dir).unwrap();
        let big = sess_dir.join("sess.jsonl");
        // Write a 71 MiB sparse file so test is instant
        let f = File::create(&big).unwrap();
        f.set_len(71 * 1024 * 1024).unwrap();
        let st = Status {
            name: "bigw".into(),
            role: Role::Worker,
            state: State::Stopped,
            headline: "done".into(),
            milestones: vec![],
            completed: 0,
            started: 1000,
            updated: 1000,
            heartbeat: 1000,
            pid: 999_999_999,
            tmux: None,
            model: None,
            thinking: None,
            cost: 0.0,
            tokens: 0,
            context: None,
            ctx_tokens: None,
            ctx_window: None,
            ctx_limit: None,
            compacted: None,
            activity: vec![],
            activity_at: 0,
            pending: vec![],
            session_file: Some(big.to_string_lossy().into_owned()),
            error: None,
            signal: None,
            tool: None,
            caps: None,
            where_dir: None,
            node: None,
            identity: None,
            offline: None,
            routine: None,
            archived: None,
            mail: None,
            background: None,
            subagent_cost: None,
        };
        write_json(&paths.status("bigw"), &st).unwrap();

        let t0 = from_local(2026, 12, 1, 8, 0, 0).unwrap();
        add_one_off(&paths, "+1m", "bigw", "wake up", None, None, "boss", t0).unwrap();
        let evs = tick(&paths, t0 + 120_000);
        assert_eq!(evs.len(), 1);
        assert!(!evs[0].result.ok);
        assert!(evs[0].result.detail.contains("70 MB"), "detail={}", evs[0].result.detail);

        // Boss received a notice about the failed resume
        let boss_msgs = crate::store::message_files(&paths.inbox(BOSS));
        assert_eq!(boss_msgs.len(), 1);
        let m: Msg = read_json(&paths.inbox(BOSS).join(&boss_msgs[0])).unwrap();
        assert_eq!(m.kind, MsgKind::Notice);
        assert!(m.text.contains("bigw"));
        assert!(m.text.contains("70 MB"));
        // bigw inbox stayed empty
        assert!(crate::store::message_files(&paths.inbox("bigw")).is_empty());
    }

    #[test]
    fn recurring_catch_up_vs_no_catch_up() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let now_real = crate::fs_util::now_ms();
        let boss_st = Status {
            name: BOSS.into(),
            role: Role::Boss,
            state: State::Idle,
            headline: "ok".into(),
            milestones: vec![],
            completed: 0,
            started: now_real,
            updated: now_real,
            heartbeat: now_real,
            pid: std::process::id(),
            tmux: None,
            model: None,
            thinking: None,
            cost: 0.0,
            tokens: 0,
            context: None,
            ctx_tokens: None,
            ctx_limit: None,
            ctx_window: None,
            compacted: None,
            activity: vec![],
            activity_at: 0,
            pending: vec![],
            session_file: None,
            error: None,
            signal: None,
            tool: None,
            caps: None,
            where_dir: None,
            node: None,
            identity: None,
            offline: None,
            routine: None,
            archived: None,
            mail: None,
            background: None,
            subagent_cost: None,
        };
        write_json(&paths.status(BOSS), &boss_st).unwrap();
        assert_eq!(live_status(&paths, BOSS).unwrap().state, State::Idle);

        let t0 = from_local(2026, 12, 1, 7, 0, 0).unwrap();
        let e_catch = add_recurring(&paths, "*-*-* 08:00:00", BOSS, "catch me", None, true, None, "cli", t0).unwrap();
        let e_skip = add_recurring(&paths, "*-*-* 08:00:00", BOSS, "skip me", None, false, None, "cli", t0).unwrap();

        // Jump to 10:30 (2h30m past 08:00 -> missed > 2h grace)
        let t_after = from_local(2026, 12, 1, 10, 30, 0).unwrap();
        let evs = tick(&paths, t_after);
        assert_eq!(evs.len(), 2);

        let catch_ev = evs.iter().find(|e| e.entry_id == e_catch.id).unwrap();
        assert!(catch_ev.result.ok && !catch_ev.result.skipped);
        let skip_ev = evs.iter().find(|e| e.entry_id == e_skip.id).unwrap();
        assert!(skip_ev.result.ok && skip_ev.result.skipped);

        // Both advanced to tomorrow 08:00
        let tomorrow_8 = from_local(2026, 12, 2, 8, 0, 0).unwrap();
        for e in list_entries(&paths, false) {
            assert_eq!(e.next_fire, Some(tomorrow_8));
        }
    }

    #[test]
    fn worker_op_and_node_sync_enforce_self_only() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let now = from_local(2026, 12, 1, 9, 0, 0).unwrap();

        // Local worker op: worker alpha can schedule and cancel only itself
        let out = execute_worker_op(
            &paths,
            "alpha",
            &["create".into(), "+1h".into(), "".into(), "".into(), "self wake".into()],
            now,
        )
        .unwrap();
        assert!(out.contains("Scheduled sch-"));
        let id = out.split_whitespace().nth(1).unwrap().to_string();

        // Worker beta cannot see or cancel alpha's entry
        assert_eq!(execute_worker_op(&paths, "beta", &["list".into()], now).unwrap(), "(no scheduled entries)");
        assert!(execute_worker_op(&paths, "beta", &["cancel".into(), id.clone()], now).is_err());

        // Worker alpha can see and cancel its own entry
        assert!(execute_worker_op(&paths, "alpha", &["list".into()], now).unwrap().contains(&id));
        assert!(execute_worker_op(&paths, "alpha", &["cancel".into(), id], now).is_ok());

        // Remote node op queueing + orchestrator apply_node_op security check
        let node_dir = tempdir().unwrap();
        let npaths = Paths::new(node_dir.path());
        let entry = node_queue_create(&npaths, "mac-w", Some("+30m"), None, "check laptop", None, now).unwrap();
        assert_eq!(node_list_for_agent(&npaths, "mac-w").len(), 1);
        let ops = node_drain_acked(&npaths, &HashSet::new());
        assert_eq!(ops.len(), 1);

        // Applying for an agent NOT on this node is rejected
        assert!(apply_node_op(&paths, ops[0].clone(), &["other-w".into()], now).is_err());
        // Applying for an authorized agent on this node succeeds
        assert!(apply_node_op(&paths, ops[0].clone(), &["mac-w".into()], now).is_ok());
        assert!(list_entries(&paths, false).iter().any(|e| e.id == entry.id && e.target == "mac-w"));
    }
}

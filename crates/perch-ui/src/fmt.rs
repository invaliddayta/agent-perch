//! Pure formatting helpers (ports of `ui.tsx`, `usagefmt.ts`, `devices.tsx`, `attach.tsx`,
//! `settings.tsx`). No browser APIs: times come in as epoch milliseconds plus, where the local
//! zone matters, an explicit offset.

/// JS `Math.round`: halves go up (towards +∞).
pub fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// JS `Number.prototype.toFixed` for the small numbers the page shows.
pub fn fixed(x: f64, digits: usize) -> String {
    let s = to_fixed(x, digits);
    if s.starts_with('-') && s[1..].chars().all(|c| c == '0' || c == '.') {
        s[1..].to_string()
    } else {
        s
    }
}

/// JS `String(n)` for numbers: integers without ".0".
pub fn num(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        js_string(x)
    }
}

// In the browser the float → text conversions are JS's own (`toFixed`, `String(n)`), which is
// what the TS UI showed and keeps Rust's float formatter (~20 KB of code + tables) out of the
// wasm. Natively (unit tests) Rust's formatter stands in: same digits except at exact ties
// (`toFixed` rounds those up, Rust to even) and in exponent forms.
#[cfg(target_arch = "wasm32")]
fn to_fixed(x: f64, digits: usize) -> String {
    js_sys::Number::from(x)
        .to_fixed(digits as u8)
        .map(String::from)
        .unwrap_or_default()
}
#[cfg(not(target_arch = "wasm32"))]
fn to_fixed(x: f64, digits: usize) -> String {
    format!("{x:.digits$}")
}

/// JS `String(n)` for any finite number (what `JSON.stringify` writes).
#[cfg(target_arch = "wasm32")]
pub fn js_string(x: f64) -> String {
    js_sys::Number::from(x)
        .to_string_with_radix(10)
        .map(String::from)
        .unwrap_or_default()
}
#[cfg(not(target_arch = "wasm32"))]
pub fn js_string(x: f64) -> String {
    format!("{x}")
}

/// `{x}px` for CSS.
pub fn px(x: f64) -> String {
    num(x) + "px"
}

/// A number we stored ourselves (localStorage); `None` for empty or non-numeric text.
#[cfg(target_arch = "wasm32")]
pub fn parse_num(s: &str) -> Option<f64> {
    let n = wasm_bindgen::JsValue::from_str(s).unchecked_into_f64(); // JS `+s`
    (!s.trim().is_empty() && !n.is_nan()).then_some(n)
}
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_num(s: &str) -> Option<f64> {
    s.parse().ok()
}

/// JS-side float parsing in the browser (no Rust `dec2flt` tables); only called on text that is
/// already a valid JSON number, where both agree exactly.
#[cfg(target_arch = "wasm32")]
pub fn parse_f64(s: &str) -> f64 {
    js_sys::Number::parse_float(s)
}
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_f64(s: &str) -> f64 {
    s.parse().unwrap_or(f64::NAN)
}

/// "3s", "4m", "2h", "5d" since `ts`.
pub fn ago(ts: f64, now: f64) -> String {
    let s = js_round(((now - ts) / 1000.0).max(0.0)).max(0.0);
    if s < 60.0 {
        format!("{}s", s as i64)
    } else if s < 3600.0 {
        format!("{}m", js_round(s / 60.0) as i64)
    } else if s < 86400.0 {
        format!("{}h", js_round(s / 3600.0) as i64)
    } else {
        format!("{}d", js_round(s / 86400.0) as i64)
    }
}

/// "HH:MM" (24 h) of `ts` shifted by `offset_min` minutes east of UTC.
pub fn hhmm(ts: f64, offset_min: f64) -> String {
    let local = ts + offset_min * 60_000.0;
    let mins = (local / 60_000.0).floor() as i64;
    let m = mins.rem_euclid(1440);
    format!("{:02}:{:02}", m / 60, m % 60)
}

pub fn money(n: f64) -> String {
    if n >= 100.0 {
        format!("${}", fixed(n, 0))
    } else {
        format!("${}", fixed(n, 2))
    }
}

pub fn short_model(m: Option<&str>) -> String {
    m.unwrap_or("").rsplit('/').next().unwrap_or("").to_string()
}

/// Context fill level: amber from 70 %, red from 85 %.
pub fn ctx_level(pct: Option<f64>) -> &'static str {
    pct.map_or("", |p| lvl(p, 70.0, 85.0))
}

pub fn k_tok(n: f64) -> String {
    if n >= 1e6 {
        format!("{}M", fixed(n / 1e6, if n % 1e6 != 0.0 { 1 } else { 0 }))
    } else {
        format!("{}k", js_round(n / 1000.0) as i64)
    }
}

/// `/home/<user>` -> `~`.
pub fn tilde(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("/home/") {
        let end = rest.find('/').unwrap_or(rest.len());
        if end > 0 {
            return format!("~{}", &rest[end..]);
        }
    }
    p.to_string()
}

/// ~/workflows/app/fix -> ~/…/app/fix: the last two folders tell workers apart.
pub fn short_dir(d: &str) -> String {
    let t = tilde(d);
    let parts: Vec<&str> = t.split('/').collect();
    if parts.len() > 4 {
        format!("{}/…/{}", parts[0], parts[parts.len() - 2..].join("/"))
    } else {
        t
    }
}

pub fn human_size(n: f64) -> String {
    if n < 1000.0 {
        return format!("{} B", num(n));
    }
    let u = ["kB", "MB", "GB"];
    let mut n = n;
    let mut i: i32 = -1;
    loop {
        n /= 1000.0;
        i += 1;
        if !(n >= 1000.0 && (i as usize) < u.len() - 1) {
            break;
        }
    }
    let v = if n < 10.0 {
        fixed(n, 1)
    } else {
        format!("{}", js_round(n) as i64)
    };
    format!("{v} {}", u[i as usize])
}

/// GiB as a short number: one decimal below 10.
pub fn gb(x: f64) -> String {
    if x < 9.95 {
        fixed(x, 1)
    } else {
        format!("{}", js_round(x) as i64)
    }
}
pub fn tb(x: f64) -> String {
    if x >= 1000.0 {
        format!("{}T", fixed(x / 1024.0, 1))
    } else {
        format!("{}G", js_round(x) as i64)
    }
}
pub fn dur(mins: f64) -> String {
    let m = mins as i64;
    if mins < 60.0 {
        format!("{} min", num(mins))
    } else {
        format!("{} h {:02}", m / 60, m % 60)
    }
}
pub fn uptime(s: f64) -> String {
    if s < 3600.0 {
        format!("{} min", js_round(s / 60.0) as i64)
    } else if s < 86400.0 {
        format!("{} h", js_round(s / 3600.0) as i64)
    } else {
        format!(
            "{} d {} h",
            (s / 86400.0).floor() as i64,
            js_round((s % 86400.0) / 3600.0) as i64
        )
    }
}
pub fn lvl(x: f64, warn: f64, crit: f64) -> &'static str {
    if x >= crit {
        "crit"
    } else if x >= warn {
        "warn"
    } else {
        ""
    }
}

// ---------------------------------------------------------------- Local time (usage resets)

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Local timezone offset east of UTC in minutes for `ts` (browser timezone on wasm32, UTC on native tests).
#[cfg(target_arch = "wasm32")]
pub fn local_offset_min(ts: f64) -> f64 {
    -js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ts)).get_timezone_offset()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn local_offset_min(_ts: f64) -> f64 {
    0.0
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// "HH:MM" in local time.
pub fn local_hm(ts: f64) -> String {
    hhmm(ts, local_offset_min(ts))
}

fn local_parts(ts: f64) -> (i64, i64, i64, usize) {
    let local = ts + local_offset_min(ts) * 60_000.0;
    let day = (local / 86_400_000.0).floor() as i64;
    let (y, m, d) = civil_from_days(day);
    (y, m, d, (day + 4).rem_euclid(7) as usize)
}

/// "23 Nov 2026, 14:05" (en-GB medium date, short time) in local time.
pub fn local_read_time(ts: f64) -> String {
    let (y, m, d, _) = local_parts(ts);
    format!("{d} {} {y}, {}", MONTHS[(m - 1) as usize], local_hm(ts))
}

/// Exact compact reset date in local time: "30 Nov 23:00" (or "now" when already past).
pub fn exact_reset_text(at: Option<f64>, t: f64) -> String {
    let Some(at) = at.filter(|a| *a != 0.0) else {
        return String::new();
    };
    if at - t <= 0.0 {
        return "now".into();
    }
    let m = js_round(at / 60_000.0) * 60_000.0; // resets come as hh:59:59.9
    let (_, mo, d, _) = local_parts(m);
    format!("{d} {} {}", MONTHS[(mo - 1) as usize], local_hm(m))
}

/// A reset as short as it stays exact enough for a card, in local time: "23:00" within a day,
/// else "6 Jul" ("now" when already past).
pub fn short_reset_text(at: Option<f64>, t: f64) -> String {
    let Some(at) = at.filter(|a| *a != 0.0) else {
        return String::new();
    };
    if at - t <= 0.0 {
        return "now".into();
    }
    let m = js_round(at / 60_000.0) * 60_000.0; // resets come as hh:59:59.9
    if at - t < 24.0 * 3_600_000.0 {
        return local_hm(m);
    }
    let (_, mo, d, _) = local_parts(m);
    format!("{d} {}", MONTHS[(mo - 1) as usize])
}

/// "in 2 h 15 min" within a day, else "Mon 23:00" (local time).
pub fn reset_text(at: Option<f64>, t: f64) -> String {
    let Some(at) = at.filter(|a| *a != 0.0) else {
        return String::new();
    };
    let ms = at - t;
    if ms <= 0.0 {
        return "now".into();
    }
    if ms < 24.0 * 3_600_000.0 {
        let min = (ms / 60_000.0).ceil() as i64;
        let h = min / 60;
        let hs = if h != 0 {
            format!("{h} h ")
        } else {
            String::new()
        };
        let ms_ = if h != 0 && min % 60 == 0 {
            String::new()
        } else {
            format!("{} min", min % 60)
        };
        return format!("in {hs}{ms_}").trim().to_string();
    }
    let m = js_round(at / 60_000.0) * 60_000.0; // resets come as hh:59:59.9
    let (_, _, _, wd) = local_parts(m);
    format!("{} {}", WEEKDAYS[wd], local_hm(m))
}

/// Usage level: amber from 80 %, red at 100 %.
pub fn usage_level(p: Option<f64>) -> &'static str {
    p.map_or("", |p| lvl(p, 80.0, 100.0))
}

pub fn percent_text(p: f64) -> String {
    if p > 0.0 && p < 0.01 {
        return "<0.01%".into();
    }
    if p > 99.99 && p < 100.0 {
        return ">99.99%".into();
    }
    // `Intl.NumberFormat("en-GB", {maximumFractionDigits: 2})`
    let s = fixed(p, 2);
    if s.contains('.') {
        format!("{}%", s.trim_end_matches('0').trim_end_matches('.'))
    } else {
        format!("{s}%")
    }
}

/// Minutes or hours left until `ms`: "2 h 5 min" / "14 min".
pub fn left(ms: f64, now: f64) -> String {
    let m = js_round((ms - now) / 60_000.0).max(0.0) as i64;
    if m >= 60 {
        format!("{} h {} min", m / 60, m % 60)
    } else {
        format!("{m} min")
    }
}

// ---------------------------------------------------------------- app update state (settings.tsx)

/// "0.21 (e9d014b)" -> ("0.21", "e9d014b")
pub fn split_version(v: &str) -> (String, String) {
    if let Some(open) = v.rfind('(')
        && v.ends_with(')')
    {
        let head = v[..open].trim_end();
        let hash = &v[open + 1..v.len() - 1];
        if !head.is_empty()
            && !head.contains(char::is_whitespace)
            && !hash.is_empty()
            && hash.chars().all(|c| c.is_alphanumeric() || c == '_')
        {
            return (head.to_string(), hash.to_string());
        }
    }
    (v.to_string(), String::new())
}

pub fn cut(t: &str, n: usize) -> String {
    if t.chars().count() > n {
        format!("{}…", t.chars().take(n - 1).collect::<String>())
    } else {
        t.to_string()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Upd {
    pub kind: &'static str,
    pub title: String,
    pub sub: Option<String>,
    pub act: Option<&'static str>,
}

/// Word after "update " or "installing " that starts with a digit.
fn upd_version(u: &str) -> String {
    for key in ["update ", "installing "] {
        let mut from = 0;
        while let Some(i) = u[from..].find(key) {
            let rest = &u[from + i + key.len()..];
            if rest.starts_with(|c: char| c.is_ascii_digit()) {
                return rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
                    .collect();
            }
            from += i + key.len();
        }
    }
    String::new()
}

/// One clear state from the app's update text, the server's newest build and a check in flight.
pub fn upd_state(update: &str, code: f64, latest: Option<(f64, &str)>, busy: bool) -> Upd {
    let u = update;
    let ver = upd_version(u);
    let newer = match latest {
        Some((c, name)) if c > code => split_version(name).0,
        _ => String::new(),
    };
    let up = |kind, title: String, sub: Option<String>, act| Upd {
        kind,
        title,
        sub,
        act,
    };
    if u.starts_with("installing") {
        return up(
            "busy",
            format!("Installing {ver}…"),
            Some("The app restarts.".into()),
            None,
        );
    }
    if u.contains("waits for your confirmation") {
        let t = if newer.is_empty() {
            "Update".to_string()
        } else {
            newer.clone()
        };
        return up(
            "new",
            format!("{t} ready to install"),
            Some("Confirm the system prompt.".into()),
            Some("Install"),
        );
    }
    if u.contains("Install unknown apps") {
        return up(
            "warn",
            "Updates need one permission".into(),
            Some("Tap the notification “Allow perch to update itself” and turn on “Allow from this source”.".into()),
            Some("Show again"),
        );
    }
    if busy {
        return up(
            "busy",
            if newer.is_empty() {
                "Checking…".into()
            } else {
                format!("Downloading {newer}…")
            },
            None,
            None,
        );
    }
    if u.starts_with("update failed") || u.starts_with("update not installed") {
        let rest = u
            .trim_start_matches("update failed")
            .trim_start_matches("update not installed");
        let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
        return up(
            "err",
            "Update failed".into(),
            Some(cut(rest, 90)),
            Some("Retry"),
        );
    }
    if u.contains("installs when you leave") {
        return up(
            "new",
            format!("{ver} is ready"),
            Some("Installs when you leave the app.".into()),
            Some("Install now"),
        );
    }
    if !newer.is_empty() {
        return up(
            "new",
            format!("Update {newer} available"),
            None,
            Some("Update now"),
        );
    }
    up("ok", "Up to date".into(), None, Some("Check for updates"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_and_money() {
        assert_eq!(ago(0.0, 59_000.0), "59s");
        assert_eq!(ago(0.0, 90_000.0), "2m");
        assert_eq!(ago(0.0, 3_600_000.0 * 5.0), "5h");
        assert_eq!(ago(0.0, 86_400_000.0 * 3.0), "3d");
        assert_eq!(ago(10.0, 0.0), "0s");
        assert_eq!(money(3.456), "$3.46");
        assert_eq!(money(123.4), "$123");
        assert_eq!(k_tok(2_000_000.0), "2M");
        assert_eq!(k_tok(1_500_000.0), "1.5M");
        assert_eq!(k_tok(45_400.0), "45k");
        assert_eq!(ctx_level(Some(86.0)), "crit");
        assert_eq!(ctx_level(Some(70.0)), "warn");
        assert_eq!(ctx_level(None), "");
        assert_eq!(short_model(Some("anthropic/claude-x")), "claude-x");
    }

    #[test]
    fn paths_and_names() {
        assert_eq!(tilde("/home/alice/src/x"), "~/src/x");
        assert_eq!(tilde("/root/x"), "/root/x");
        assert_eq!(
            short_dir("/home/a/workflows/app/fix"),
            "~/workflows/app/fix"
        );
        assert_eq!(short_dir("/home/a/w/x/app/fix"), "~/…/app/fix");
        assert_eq!(short_dir("/home/a/x/y"), "~/x/y");
        assert_eq!(human_size(999.0), "999 B");
        assert_eq!(human_size(1500.0), "1.5 kB");
        assert_eq!(human_size(25_000_000.0), "25 MB");
        assert_eq!(human_size(3e12), "3000 GB");
        assert_eq!(gb(3.24), "3.2");
        assert_eq!(gb(31.6), "32");
        assert_eq!(tb(2048.0), "2.0T");
        assert_eq!(dur(75.0), "1 h 15");
        assert_eq!(uptime(90_000.0), "1 d 1 h");
    }

    #[test]
    fn clocks_and_resets() {
        assert_eq!(hhmm(0.0, 60.0), "01:00");
        assert_eq!(hhmm(0.0, -90.0), "22:30");
        // Native tests use UTC (offset 0).
        assert_eq!(local_hm(1_782_907_200_000.0), "12:00");
        assert_eq!(local_hm(1_768_478_400_000.0), "12:00");
        assert_eq!(local_read_time(1_782_907_200_000.0), "1 Jul 2026, 12:00");
        let t = 1_000_000_000_000.0;
        assert_eq!(reset_text(None, t), "");
        assert_eq!(reset_text(Some(t - 1.0), t), "now");
        assert_eq!(
            reset_text(Some(t + 2.0 * 3_600_000.0 + 15.0 * 60_000.0), t),
            "in 2 h 15 min"
        );
        assert_eq!(reset_text(Some(t + 3_600_000.0), t), "in 1 h");
        assert_eq!(reset_text(Some(t + 59_000.0), t), "in 1 min");
        // 2026-07-06T20:59:59.900Z = Monday 20:59:59 UTC -> rounds to 21:00.
        assert_eq!(
            reset_text(Some(1_783_371_599_900.0), 1_782_907_200_000.0),
            "Mon 21:00"
        );
        assert_eq!(
            exact_reset_text(Some(1_783_371_599_900.0), 1_782_907_200_000.0),
            "6 Jul 21:00"
        );
        assert_eq!(exact_reset_text(Some(t - 1.0), t), "now");
        assert_eq!(short_reset_text(Some(1_783_371_599_900.0), 1_782_907_200_000.0), "6 Jul");
        assert_eq!(short_reset_text(Some(1_783_371_599_900.0), 1_783_371_599_900.0 - 3_600_000.0), "21:00");
        assert_eq!(short_reset_text(Some(t - 1.0), t), "now");
        assert_eq!(short_reset_text(None, t), "");
        assert_eq!(exact_reset_text(None, t), "");
    }

    #[test]
    fn percents() {
        assert_eq!(percent_text(0.001), "<0.01%");
        assert_eq!(percent_text(99.995), ">99.99%");
        assert_eq!(percent_text(12.5), "12.5%");
        assert_eq!(percent_text(12.345), "12.35%");
        assert_eq!(percent_text(100.0), "100%");
        assert_eq!(usage_level(Some(80.0)), "warn");
        assert_eq!(left(0.0 + 125.0 * 60_000.0, 0.0), "2 h 5 min");
    }

    #[test]
    fn app_updates() {
        assert_eq!(
            split_version("0.21 (e9d014b)"),
            ("0.21".into(), "e9d014b".into())
        );
        assert_eq!(split_version("0.21"), ("0.21".into(), "".into()));
        let s = upd_state("", 5.0, Some((6.0, "0.22 (abc)")), false);
        assert_eq!(
            (s.kind, s.title.as_str(), s.act),
            ("new", "Update 0.22 available", Some("Update now"))
        );
        assert_eq!(
            upd_state("", 6.0, Some((6.0, "0.22 (abc)")), false).title,
            "Up to date"
        );
        assert_eq!(
            upd_state("installing 0.22 now", 6.0, None, false).title,
            "Installing 0.22…"
        );
        let f = upd_state("update failed: no space", 6.0, None, false);
        assert_eq!((f.kind, f.sub.as_deref()), ("err", Some("no space")));
        assert_eq!(
            upd_state("", 5.0, Some((6.0, "0.22 (abc)")), true).title,
            "Downloading 0.22…"
        );
        assert_eq!(
            upd_state("update 0.22 installs when you leave", 5.0, None, false).title,
            "0.22 is ready"
        );
    }
}

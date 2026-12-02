//! Hardware telemetry host/date validation, `.jsonl`/`.jsonl.gz` range queries,
//! and 32-column CSV / JSONL export.

use chrono::{DateTime, NaiveDate};
use flate2::read::MultiGzDecoder;
use perch_types::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

pub const TELEMETRY_COLUMNS: [&str; 32] = [
    "at", "host", "state", "model", "cpu", "cores", "load", "mem.used", "mem.total", "swap.used",
    "swap.total", "temp.c", "temp.label", "disk.free", "disk.total", "uptime", "power.watts",
    "power.label", "pkg", "bat.pct", "bat.status", "bat.watts", "bat.mins", "bat.ac", "gpu.name",
    "gpu.util", "gpu.used", "gpu.total", "gpu.watts", "gpu.cap", "gpu.temp", "gpu.shared",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TelemetryRow {
    Online {
        #[serde(flatten)]
        hw: Hw,
        state: NodeState,
    },
    Offline {
        host: String,
        at: u64,
        state: NodeState,
    },
}

pub fn is_valid_telemetry_host(host: &str) -> bool {
    crate::re!(r"(?i)^[a-z0-9][a-z0-9._-]{0,252}$").is_match(host)
}

pub fn day_of(at_ms: u64) -> String {
    crate::fs_util::utc_fmt(at_ms, "%Y-%m-%d")
}

pub fn parse_day_file(filename: &str) -> Option<String> {
    let caps = crate::re!(r"^(\d{4}-\d{2}-\d{2})\.jsonl(?:\.gz)?$").captures(filename)?;
    Some(caps[1].to_string())
}

/// Strictly parse a `YYYY-MM-DD` or zoned ISO-8601 timestamp into UTC epoch milliseconds.
/// Rejects invalid calendar dates (e.g. `2026-02-31`) and naive timestamps without timezone.
pub fn parse_telemetry_bound(value: &str) -> Result<i64, String> {
    let err = || format!("invalid date or zoned ISO timestamp: {value}");
    let re = crate::re!(
        r"^(\d{4}-\d{2}-\d{2})(?:T\d{2}:\d{2}(?::\d{2}(?:\.\d{1,3})?)?(?:Z|[+-]\d{2}:\d{2}))?$"
    );
    let caps = re.captures(value).ok_or_else(err)?;
    let date_part = &caps[1];
    let date = NaiveDate::parse_from_str(date_part, "%Y-%m-%d").map_err(|_| err())?;
    if date.format("%Y-%m-%d").to_string() != date_part {
        return Err(err());
    }
    if value.len() == 10 {
        return Ok(date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis());
    }
    // `THH:MM` directly followed by the zone gets `:00` seconds.
    let after_t = &value[11..];
    let tz_pos = after_t.find(['Z', '+', '-']).ok_or_else(err)?;
    let normalized = if tz_pos == 5 {
        format!("{date_part}T{}:00{}", &after_t[..5], &after_t[5..])
    } else {
        value.to_string()
    };
    DateTime::parse_from_rfc3339(&normalized).map(|dt| dt.timestamp_millis()).map_err(|_| err())
}

pub fn csv_escape(s: &str) -> String {
    if s.contains(['"', ',', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn json_cell(v: Option<&serde_json::Value>) -> String {
    match v {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => csv_escape(s),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        Some(serde_json::Value::Number(n)) => js_number(n),
        Some(other) => csv_escape(&other.to_string()),
    }
}

/// As JS `String(n)`: whole numbers without a fraction (the rows hold `0.0` for an f64 field
/// that TS wrote as `0`).
fn js_number(n: &serde_json::Number) -> String {
    match n.as_f64() {
        Some(f) if n.is_f64() && f.is_finite() && f.fract() == 0.0 && f.abs() < 9e15 => format!("{}", f as i64),
        _ => n.to_string(),
    }
}

pub fn telemetry_csv_row(row: &serde_json::Value) -> String {
    let cell = |col: &str| json_cell(col.split('.').try_fold(row, |v, part| v.get(part)));
    TELEMETRY_COLUMNS.map(cell).join(",")
}

fn read_day_text(plain_file: &Path) -> Result<String, String> {
    match fs::read_to_string(plain_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let gz_path = format!("{}.gz", plain_file.display());
            let mut out = String::new();
            File::open(&gz_path)
                .and_then(|f| MultiGzDecoder::new(f).read_to_string(&mut out))
                .map_err(|err| format!("{gz_path}: {err}"))?;
            Ok(out)
        }
        r => r.map_err(|e| format!("{}: {e}", plain_file.display())),
    }
}

/// Query telemetry rows for `host` in `[from, to)` across `.jsonl` and `.jsonl.gz` files.
pub fn query_telemetry(
    root: &Path,
    host: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Vec<(String, serde_json::Value)>, String> {
    if host.is_empty() || !is_valid_telemetry_host(host) {
        return Err("expected one device hostname or node name".into());
    }
    let from_ms = from.map(parse_telemetry_bound).transpose()?.unwrap_or(i64::MIN);
    let to_ms = to.map(parse_telemetry_bound).transpose()?.unwrap_or(i64::MAX);
    if from_ms >= to_ms {
        return Err("--from must be before --to".into());
    }
    let dir = root.join(host);
    let rd = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let days: BTreeSet<String> =
        rd.flatten().filter_map(|e| parse_day_file(&e.file_name().to_string_lossy())).collect();

    let mut rows = Vec::new();
    for day in days {
        let start = parse_telemetry_bound(&day)?;
        let end = start.saturating_add(86_400_000);
        if start >= to_ms || end <= from_ms {
            continue;
        }
        let data = read_day_text(&dir.join(format!("{day}.jsonl")))?;
        for line in data.split('\n').filter(|l| !l.is_empty()) {
            let row: serde_json::Value =
                serde_json::from_str(line).map_err(|e| format!("invalid jsonl row: {e}"))?;
            let at = row.get("at").and_then(|v| v.as_i64()).unwrap_or(0);
            if at < from_ms || at >= to_ms {
                continue;
            }
            rows.push((line.to_string(), row));
        }
    }
    Ok(rows)
}

/// Export telemetry as 32-column CSV (with header) or raw JSONL lines.
pub fn export_telemetry(
    root: &Path,
    host: &str,
    from: Option<&str>,
    to: Option<&str>,
    as_csv: bool,
) -> Result<String, String> {
    let rows = query_telemetry(root, host, from, to)?;
    let mut lines = Vec::new();
    if as_csv {
        lines.push(TELEMETRY_COLUMNS.join(","));
        lines.extend(rows.iter().map(|(_, row)| telemetry_csv_row(row)));
    } else {
        lines.extend(rows.into_iter().map(|(raw, _)| raw));
    }
    Ok(lines.iter().map(|l| format!("{l}\n")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn host_and_date_validation() {
        assert!(is_valid_telemetry_host("laptop"));
        assert!(is_valid_telemetry_host("node-01.tail.ts.net"));
        assert!(!is_valid_telemetry_host("../laptop"));
        assert!(!is_valid_telemetry_host(""));
        assert!(!is_valid_telemetry_host(".hidden"));

        assert!(parse_telemetry_bound("2026-11-20").is_ok());
        assert!(parse_telemetry_bound("2026-11-20T23:58:40Z").is_ok());
        assert!(parse_telemetry_bound("2026-11-20T23:58+02:00").is_ok());
        assert!(parse_telemetry_bound("2026-02-31").is_err());
        assert!(parse_telemetry_bound("2026-11-20T23:58:40").is_err());
    }

    #[test]
    fn query_and_export_multi_member_gzip_and_csv() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("laptop");
        fs::create_dir_all(&dir).unwrap();

        let midnight = parse_telemetry_bound("2026-11-21").unwrap() as u64;
        let row1 = serde_json::json!({
            "host": "kernel-host", "at": midnight - 90_000, "state": "on",
            "model": "CPU, \"example\"", "cpu": 0, "cores": 16, "load": 0.01, "uptime": 100,
            "mem": { "used": 1.0, "total": 32 }, "swap": { "used": 0, "total": 4 },
            "temp": { "c": 40, "label": "CPU" }, "power": { "watts": 10, "label": "System power" },
            "gpu": { "name": "GPU", "util": 12, "used": 100, "total": 1000 }
        });
        let gap = serde_json::json!({ "host": "laptop", "at": midnight - 80_000, "state": "off" });
        let late = serde_json::json!({
            "host": "kernel-host", "at": midnight - 2_000, "state": "on",
            "model": "CPU, \"example\"", "cpu": 0, "cores": 16, "load": 0.01, "uptime": 100,
            "mem": { "used": 1.0, "total": 32 }, "swap": { "used": 0, "total": 4 },
            "power": { "watts": 10, "label": "System power" }
        });
        let today_row = serde_json::json!({ "host": "kernel-host", "at": midnight + 30_000, "state": "on" });

        // Write two concatenated gzip members into 2026-11-20.jsonl.gz (like late append after rotation)
        let mut gz_bytes = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut gz_bytes, Compression::default());
            writeln!(enc, "{row1}").unwrap();
            writeln!(enc, "{gap}").unwrap();
            enc.finish().unwrap();
        }
        {
            let mut enc = GzEncoder::new(&mut gz_bytes, Compression::default());
            writeln!(enc, "{late}").unwrap();
            enc.finish().unwrap();
        }
        fs::write(dir.join("2026-11-20.jsonl.gz"), gz_bytes).unwrap();
        fs::write(dir.join("2026-11-21.jsonl"), format!("{today_row}\n")).unwrap();

        let jsonl = export_telemetry(
            tmp.path(),
            "laptop",
            Some("2026-11-20T23:58:40Z"),
            Some("2026-11-21"),
            false,
        )
        .unwrap();
        let lines: Vec<&str> = jsonl.trim().lines().collect();
        assert_eq!(lines.len(), 2);

        let csv = export_telemetry(
            tmp.path(),
            "laptop",
            Some("2026-11-20T23:58:40Z"),
            None,
            true,
        )
        .unwrap();
        let clines: Vec<&str> = csv.trim().lines().collect();
        assert_eq!(clines.len(), 4); // header + gap + late + today
        assert_eq!(clines[0].split(',').count(), 32);
        assert!(clines[0].contains("power.watts"));
        assert!(clines[1].contains(",laptop,off,"));
        assert!(clines[2].contains("kernel-host,on,\"CPU, \"\"example\"\"\",0,16"));
    }
}

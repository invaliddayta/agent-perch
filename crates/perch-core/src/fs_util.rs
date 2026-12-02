//! Atomic file helpers, private permission checks, ID generation, and /proc utilities.

use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Unix milliseconds as UTC in a chrono `strftime` format (1970 when out of range).
pub fn utc_fmt(ms: u64, fmt: &str) -> String {
    let dt = chrono::DateTime::from_timestamp_millis(ms as i64).unwrap_or_default();
    dt.format(fmt).to_string()
}

/// `ms` as an ISO 8601 UTC time with milliseconds (JS `Date.toISOString`).
pub fn iso_ms(ms: u64) -> String {
    utc_fmt(ms, "%Y-%m-%dT%H:%M:%S%.3fZ")
}

/// Base36-encode a u64 (matching JS `Date.now().toString(36)`).
fn to_base36(mut n: u64) -> String {
    let mut out = Vec::new();
    loop {
        out.insert(0, char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
        if n == 0 {
            return out.into_iter().collect();
        }
    }
}

/// Fill `buf` from the kernel CSPRNG (`/dev/urandom`; Linux-only targets).
pub fn fill_random(buf: &mut [u8]) {
    use std::io::Read;
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .expect("/dev/urandom unavailable");
}

/// Lowercase hex encoding.
pub fn to_hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    fill_random(&mut buf);
    to_hex(&buf)
}

/// RFC 4122 version-4 UUID string (lowercase).
pub fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    fill_random(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = to_hex(&b);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// Generates `${prefix}${Date.now().toString(36)}${randomBytes(3).toString("hex")}`.
pub fn gen_id(prefix: &str) -> String {
    format!("{prefix}{}{}", to_base36(now_ms()), random_hex(3))
}

pub fn write_json<T: Serialize>(file: &Path, data: &T) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = file.with_file_name(format!(
        "{}.{}.{}.tmp",
        file.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id(),
        random_hex(3)
    ));
    let mut json = serde_json::to_string_pretty(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    json.push('\n');
    fs::write(&tmp, json)?;
    fs::rename(&tmp, file)?;
    Ok(())
}

pub fn read_json<T: DeserializeOwned>(file: &Path) -> Option<T> {
    serde_json::from_str(&fs::read_to_string(file).ok()?).ok()
}

pub fn append_jsonl<T: Serialize>(file: &Path, data: &T) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let mut f = OpenOptions::new().create(true).append(true).open(file)?;
    f.write_all(line.as_bytes())?;
    Ok(())
}

pub fn read_jsonl<T: DeserializeOwned>(file: &Path, last: Option<usize>) -> Vec<T> {
    let text = fs::read_to_string(file).unwrap_or_default();
    let lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
    let start = lines.len().saturating_sub(last.unwrap_or(usize::MAX));
    lines[start..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

pub fn read_text(file: &Path) -> Option<String> {
    fs::read_to_string(file).ok()
}

pub fn write_text(file: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = file.with_file_name(format!(
        "{}.{}.tmp",
        file.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, file)?;
    Ok(())
}

pub fn mtime_ms(file: &Path) -> u64 {
    fs::metadata(file)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn boot_time_ms() -> Option<u64> {
    if let Ok(n) = std::env::var("PERCH_BOOT_TIME").unwrap_or_default().trim().parse() {
        return Some(n);
    }
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let secs: u64 = stat.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())?;
    Some(secs * 1000)
}

/// Process start time (ms since epoch) from `/proc/stat` btime + `/proc/<pid>/stat` field 22.
pub fn process_start_ms(pid: u32) -> Option<u64> {
    let btime_ms = boot_time_ms()?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let after = stat.get(close + 2..)?;
    let ticks: u64 = after.split(' ').nth(19)?.parse().ok()?;
    // Linux USER_HZ = 100 -> 10 ms per tick
    Some(btime_ms.saturating_add(ticks.saturating_mul(10)))
}

pub fn pid_alive(pid: u32) -> bool {
    pid != 0
        && (unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

pub fn is_running(pid: u32, started_ms: u64) -> bool {
    pid_alive(pid) && process_start_ms(pid).is_none_or(|t| t <= started_ms.saturating_add(10_000))
}

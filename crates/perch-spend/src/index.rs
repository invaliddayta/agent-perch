//! Incremental v3 cached spend indexer.
//! Parity port of `web/spend-index.ts` (`96f524f`).

use crate::accounts::{native_charges, select_history, Charge, ChargeKind, NativeSession};
use perch_core::fs_util::{now_ms, random_hex};
use perch_core::paths::Paths;
use perch_core::store::is_valid_name;
use perch_types::SpendOwner;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const CHUNK: usize = 1 << 20;
pub const MAX_LINE: usize = 2 << 20;
pub const MAX_FILE: u64 = 512 * (CHUNK as u64);
pub const MAX_CACHE: u64 = 24 * (CHUNK as u64);
pub const MAX_DOCS: usize = 2048;
pub const MAX_NAMES: usize = 16_384;
pub const MAX_ROWS: usize = 160_000;
pub const MAX_FILE_ROWS: usize = 20_000;
pub const MAX_BYTES: u64 = 4 * 1024 * (CHUNK as u64);
const MAX_SAFE_INT: u64 = 9_007_199_254_740_991;

/// Full indexed spend result matching `web/spend-index.ts` (`IndexedSpend`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedSpend {
    pub usd: f64,
    pub missing: usize,
    pub pending: usize,
    pub stale_inputs: usize,
    pub mirrors: usize,
    pub offline: usize,
    pub at: u64,
    /// Per worker (owner name): its own sessions and the pi-subagents children it launched
    /// (Rust-only: TS counted children only in the overall total). Sums to at most `usd`
    /// (charges that no owner can be proven for stay only in the total).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owners: BTreeMap<String, OwnerSpend>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct OwnerSpend {
    pub own: f64,
    pub subagents: f64,
}

impl From<IndexedSpend> for perch_types::IndexedSpend {
    fn from(v: IndexedSpend) -> Self {
        Self {
            usd: v.usd,
            missing: v.missing,
            pending: v.pending,
            stale_inputs: v.stale_inputs,
            mirrors: v.mirrors,
            at: v.at,
        }
    }
}

impl From<perch_types::IndexedSpend> for IndexedSpend {
    fn from(v: perch_types::IndexedSpend) -> Self {
        Self {
            usd: v.usd,
            missing: v.missing,
            pending: v.pending,
            stale_inputs: v.stale_inputs,
            mirrors: v.mirrors,
            offline: 0,
            at: v.at,
            owners: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct FileIndex {
    stamp: String,
    session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    /// Shared, not copied: the previous scan, the next one and the per-scan session view all
    /// point at the same rows (memory, Rust rewrite).
    #[serde(serialize_with = "ser_rows")]
    rows: Arc<Vec<Charge>>,
    missing: usize,
    partial: bool,
}

#[derive(Debug, Clone)]
struct Input<'a> {
    owner: Option<&'a SpendOwner>,
}

/// Deterministic insertion-ordered map matching JS `Map` iteration semantics.
#[derive(Debug, Clone)]
struct OrderedMap<K, V> {
    order: Vec<K>,
    map: HashMap<K, V>,
}

impl<K: Eq + std::hash::Hash + Clone, V> OrderedMap<K, V> {
    fn new() -> Self {
        Self {
            order: Vec::new(),
            map: HashMap::new(),
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn contains_key(&self, k: &K) -> bool {
        self.map.contains_key(k)
    }

    fn get(&self, k: &K) -> Option<&V> {
        self.map.get(k)
    }

    fn insert(&mut self, k: K, v: V) {
        if !self.map.contains_key(&k) {
            self.order.push(k.clone());
        }
        self.map.insert(k, v);
    }

    fn remove(&mut self, k: &K) -> Option<V> {
        let out = self.map.remove(k)?;
        if let Some(pos) = self.order.iter().position(|x| x == k) {
            self.order.remove(pos);
        }
        Some(out)
    }

    fn keys(&self) -> impl Iterator<Item = &K> {
        self.order.iter()
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.order.iter().filter_map(|k| self.map.get(k))
    }

    fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.order
            .iter()
            .filter_map(|k| self.map.get(k).map(|v| (k, v)))
    }
}

fn time_re() -> &'static Regex {
    perch_core::re!(r"^[0-9T:Z.+-]{1,48}$")
}

// Used in loops, where clippy takes the macro for a regex compiled per pass.
fn run_slot_re() -> &'static Regex {
    perch_core::re!(r"^run-(\d{1,4})$")
}

fn ordinal_re() -> &'static Regex {
    perch_core::re!(r"^_(\d{1,4})_meta\.json$")
}

fn valid_usd(v: f64) -> bool {
    v.is_finite() && (0.0..1e8).contains(&v)
}

fn json_usd(v: Option<&Value>) -> Option<f64> {
    let n = v?.as_f64()?;
    valid_usd(n).then_some(n)
}

fn valid_id(s: &str) -> bool {
    perch_core::re!(r"^[A-Za-z0-9_-]{1,128}$").is_match(s)
}

fn valid_time(s: &str) -> bool {
    s.is_empty() || time_re().is_match(s)
}

fn valid_count(v: Option<&Value>) -> Option<u64> {
    let val = v?;
    if let Some(u) = val.as_u64() {
        return (u <= MAX_SAFE_INT).then_some(u);
    }
    if let Some(f) = val.as_f64()
        && f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (MAX_SAFE_INT as f64) {
            return Some(f as u64);
        }
    None
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Validates ISO-8601 date/time strings matching `TIME` that JS `Date.parse()` accepts.
fn is_valid_js_date(s: &str) -> bool {
    if !time_re().is_match(s) {
        return false;
    }
    // Split optional T time part
    let (date_part, time_part) = match s.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };

    // Parse date: YYYY | YYYY-MM | YYYY-MM-DD (or signed +/-YYYYYY)
    let (year, rest) = if let Some(r) = date_part
        .strip_prefix('+')
        .or_else(|| date_part.strip_prefix('-'))
    {
        if r.len() < 6 || !r.as_bytes()[..6].iter().all(u8::is_ascii_digit) {
            return false;
        }
        let y: i32 = date_part[..7].parse().ok().unwrap_or(0);
        (y, &r[6..])
    } else {
        if date_part.len() < 4 || !date_part.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
            return false;
        }
        let y: i32 = match date_part[..4].parse() {
            Ok(v) => v,
            Err(_) => return false,
        };
        (y, &date_part[4..])
    };

    let (month, day) = if rest.is_empty() {
        (1u32, 1u32)
    } else {
        let Some(r) = rest.strip_prefix('-') else {
            return false;
        };
        if r.len() < 2 || !r.as_bytes()[..2].iter().all(u8::is_ascii_digit) {
            return false;
        }
        let m: u32 = match r[..2].parse() {
            Ok(v) => v,
            Err(_) => return false,
        };
        if !(1..=12).contains(&m) {
            return false;
        }
        let r2 = &r[2..];
        if r2.is_empty() {
            (m, 1u32)
        } else {
            let Some(d_str) = r2.strip_prefix('-') else {
                return false;
            };
            if d_str.len() != 2 || !d_str.as_bytes().iter().all(u8::is_ascii_digit) {
                return false;
            }
            let d: u32 = match d_str.parse() {
                Ok(v) => v,
                Err(_) => return false,
            };
            if d < 1 || d > days_in_month(year, m) {
                return false;
            }
            (m, d)
        }
    };
    let _ = (month, day);

    let Some(tp) = time_part else {
        return true;
    };

    // Split timezone suffix: Z, +HH:MM, -HH:MM, +HHMM, -HHMM
    let (clock, tz) = if let Some(c) = tp.strip_suffix('Z') {
        (c, Some("Z"))
    } else if let Some(idx) = tp.rfind(['+', '-']) {
        (&tp[..idx], Some(&tp[idx..]))
    } else {
        (tp, None)
    };

    if let Some(tz_str) = tz
        && tz_str != "Z" {
            let digits = &tz_str[1..];
            let (th, tm) = if digits.len() == 5 && digits.as_bytes()[2] == b':' {
                (&digits[..2], &digits[3..])
            } else if digits.len() == 4 {
                (&digits[..2], &digits[2..])
            } else {
                return false;
            };
            if !th.as_bytes().iter().all(u8::is_ascii_digit)
                || !tm.as_bytes().iter().all(u8::is_ascii_digit)
            {
                return false;
            }
            let h: u32 = th.parse().unwrap_or(99);
            let m: u32 = tm.parse().unwrap_or(99);
            if h > 23 || m > 59 {
                return false;
            }
        }

    // Parse clock: HH:MM | HH:MM:SS | HH:MM:SS.fff...
    let (hms, frac) = match clock.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (clock, None),
    };
    if let Some(f) = frac
        && (f.is_empty() || !f.as_bytes().iter().all(u8::is_ascii_digit)) {
            return false;
        }
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return false;
    }
    if !parts
        .iter()
        .all(|p| p.len() == 2 && p.as_bytes().iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    let hh: u32 = parts[0].parse().unwrap_or(99);
    let mm: u32 = parts[1].parse().unwrap_or(99);
    let ss: u32 = if parts.len() == 3 {
        parts[2].parse().unwrap_or(99)
    } else {
        0
    };
    if hh == 24 {
        let frac_zero = frac.is_none_or(|f| f.bytes().all(|b| b == b'0'));
        return mm == 0 && ss == 0 && frac_zero;
    }
    hh <= 23 && mm <= 59 && ss <= 59
}

/// Lexical POSIX path resolution matching Node's `path.resolve` without following symlinks.
pub(crate) fn lexical_resolve(base: Option<&str>, path: &str) -> String {
    let combined = if path.starts_with('/') {
        path.to_string()
    } else if let Some(b) = base {
        let base_abs = if b.starts_with('/') {
            b.to_string()
        } else {
            let cwd = std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("/"))
                .to_string_lossy()
                .into_owned();
            format!("{cwd}/{b}")
        };
        if path.is_empty() {
            base_abs
        } else {
            format!("{base_abs}/{path}")
        }
    } else {
        let cwd = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .to_string_lossy()
            .into_owned();
        if path.is_empty() {
            cwd
        } else {
            format!("{cwd}/{path}")
        }
    };

    let mut stack: Vec<&str> = Vec::new();
    for part in combined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            seg => stack.push(seg),
        }
    }
    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}

fn posix_dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

fn posix_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "";
    }
    match trimmed.rfind('/') {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    }
}

fn posix_join(a: &str, b: &str) -> String {
    if a == "/" {
        format!("/{b}")
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

fn meta_mtime_ns(m: &fs::Metadata) -> i128 {
    (m.mtime() as i128) * 1_000_000_000 + (m.mtime_nsec() as i128)
}

fn meta_ctime_ns(m: &fs::Metadata) -> i128 {
    (m.ctime() as i128) * 1_000_000_000 + (m.ctime_nsec() as i128)
}

struct OpenedRegular {
    file: File,
    dev: u64,
    ino: u64,
    size: u64,
    uid: u32,
    mode: u32,
    nlink: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    stamp: String,
}

fn open_regular(path: &str) -> io::Result<OpenedRegular> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let st = file.metadata()?;
    if !st.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let dev = st.dev();
    let ino = st.ino();
    let size = st.size();
    let mtime_ns = meta_mtime_ns(&st);
    let ctime_ns = meta_ctime_ns(&st);
    let stamp = format!("{dev}:{ino}:{size}:{mtime_ns}:{ctime_ns}");
    Ok(OpenedRegular {
        file,
        dev,
        ino,
        size,
        uid: st.uid(),
        mode: st.mode(),
        nlink: st.nlink(),
        mtime_ns,
        ctime_ns,
        stamp,
    })
}

fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

fn ser_rows<S: serde::Serializer>(rows: &Arc<Vec<Charge>>, s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(rows.iter())
}

fn json_fd<F>(path: &str, limit: u64, private_file: bool, budget: Option<F>) -> io::Result<Value>
where
    F: FnOnce(u64) -> io::Result<()>,
{
    let buf = read_fd(path, limit, private_file, budget)?;
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_fd<F>(path: &str, limit: u64, private_file: bool, budget: Option<F>) -> io::Result<Vec<u8>>
where
    F: FnOnce(u64) -> io::Result<()>,
{
    let opened = open_regular(path)?;
    if opened.size > limit
        || (private_file
            && (opened.uid != current_uid()
                || (opened.mode & 0o077) != 0
                || opened.nlink != 1))
    {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "unsafe metadata"));
    }
    if let Some(check) = budget {
        check(opened.size)?;
    }
    let size = opened.size as usize;
    let mut buf = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        let n = opened.file.read_at(&mut buf[off..], off as u64)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        off += n;
    }
    let after = opened.file.metadata()?;
    if meta_ctime_ns(&after) != opened.ctime_ns {
        return Err(io::Error::other("metadata changed"));
    }
    Ok(buf)
}

fn safe_dir(path: &str, private_dir: bool) -> bool {
    let Ok(st) = fs::symlink_metadata(path) else {
        return false;
    };
    st.file_type().is_dir()
        && (!private_dir || (st.uid() == current_uid() && (st.mode() & 0o077) == 0))
}

/// The v3 cache as written, parsed straight into typed rows (no `Value` tree: a 24 MiB cache
/// would cost ~10x that as `Value`). Every field is checked as strictly as the TS reader.
#[derive(Deserialize)]
struct CacheV3 {
    v: u64,
    files: Vec<(String, CacheEntry)>,
}

#[derive(Deserialize)]
struct CacheEntry {
    stamp: String,
    session: String,
    /// Absent is fine; `null` or a non-string is not (as TS).
    #[serde(default, deserialize_with = "some_str")]
    parent: Option<String>,
    missing: f64,
    partial: bool,
    rows: Vec<Charge>,
}

fn some_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

fn parse_cache_entry(e: CacheEntry) -> Option<FileIndex> {
    if e.stamp.len() > 180 || !perch_core::re!(r"^\d+:\d+:\d+:-?\d+:-?\d+$").is_match(&e.stamp) || !valid_id(&e.session) {
        return None;
    }
    if let Some(p) = &e.parent
        && (p.len() > 4096 || p.contains('\0') || lexical_resolve(None, p) != *p) {
            return None;
        }
    let m = e.missing;
    if !(m.is_finite() && m >= 0.0 && m.fract() == 0.0 && m <= MAX_SAFE_INT as f64) {
        return None;
    }
    if e.rows.len() > MAX_FILE_ROWS
        || !e.rows.iter().all(|Charge(id, t, usd, _)| valid_id(id) && valid_time(t) && valid_usd(*usd))
    {
        return None;
    }
    Some(FileIndex {
        stamp: e.stamp,
        session: e.session,
        parent: e.parent,
        rows: Arc::new(e.rows),
        missing: m as usize,
        partial: e.partial,
    })
}

fn process_row(ix: &mut FileIndex, raw: &[u8], file_path: &str) {
    let Ok(x) = serde_json::from_slice::<Value>(raw) else {
        ix.missing += 1;
        return;
    };
    let Some(obj) = x.as_object() else {
        ix.missing += 1;
        return;
    };
    if ix.session.is_empty() {
        let ty = obj.get("type").and_then(Value::as_str);
        let id = obj.get("id").and_then(Value::as_str);
        if ty != Some("session") || !id.is_some_and(valid_id) {
            return;
        }
        ix.session = id.unwrap().to_ascii_lowercase();
        if let Some(ps) = obj.get("parentSession").and_then(Value::as_str)
            && ps.len() <= 4096 && !ps.contains('\0') {
                let dir = posix_dirname(file_path);
                ix.parent = Some(lexical_resolve(Some(&dir), ps));
            }
        return;
    }

    let ty = obj.get("type").and_then(Value::as_str);
    let kind = match ty {
        Some("message")
            if obj
                .get("message")
                .and_then(Value::as_object)
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some("assistant") =>
        {
            Some(ChargeKind::Assistant)
        }
        Some("compaction") => Some(ChargeKind::Compaction),
        Some("branch_summary") => Some(ChargeKind::BranchSummary),
        Some("cache_warm") => Some(ChargeKind::CacheWarm),
        Some("usage") if obj.get("kind").and_then(Value::as_str) == Some("cache_warm") => {
            Some(ChargeKind::CacheWarm)
        }
        _ => None,
    };
    let Some(kind) = kind else {
        return;
    };

    let usage_obj = if kind == ChargeKind::Assistant {
        obj.get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("usage"))
    } else {
        obj.get("usage")
    };
    let value = usage_obj
        .and_then(Value::as_object)
        .and_then(|u| u.get("cost"))
        .and_then(Value::as_object)
        .and_then(|c| c.get("total"));

    let id = obj.get("id").and_then(Value::as_str);
    let Some(cost) = json_usd(value) else {
        ix.missing += 1;
        return;
    };
    if !id.is_some_and(valid_id) || ix.rows.len() >= MAX_FILE_ROWS {
        ix.missing += 1;
        return;
    }

    let ts = match obj.get("timestamp").and_then(Value::as_str) {
        Some(t) if valid_time(t) && is_valid_js_date(t) => t.to_string(),
        _ => String::new(),
    };
    Arc::make_mut(&mut ix.rows).push(Charge(id.unwrap().to_string(), ts, cost, kind));
}

fn remote_id(path: &str) -> Option<String> {
    perch_core::re!(r"(?i)_([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})\.jsonl$")
        .captures(posix_basename(path))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_ascii_lowercase())
}

fn sanitize_agent(agent: &str) -> String {
    agent
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Deterministic roster identity key matching `spendRosterKey` in `web/spend-index.ts`.
pub fn spend_roster_key(agents: &[SpendOwner]) -> String {
    let tuples: Vec<(&str, Option<&str>, Option<&str>)> = agents
        .iter()
        .map(|a| (a.name.as_str(), a.session_file.as_deref(), a.node.as_deref()))
        .collect();
    serde_json::to_string(&tuples).unwrap_or_else(|_| "[]".to_string())
}

#[derive(Debug, Clone)]
struct PluginChild {
    session: String,
    index: Option<u32>,
}

#[derive(Debug, Clone)]
struct Manifest {
    parent: String,
    run: String,
    index: Option<u32>,
    child: Option<String>,
    usd: f64,
    at: u64,
    conflict: bool,
}

/// Incremental v3 cached spend indexer.
pub struct SpendIndex {
    paths: Paths,
    cache: String,
    pause_ms: u64,
    pulse: Box<dyn FnMut() + Send>,
    previous: OrderedMap<String, FileIndex>,
    loaded: bool,
    buf: Vec<u8>,
    pub bytes_read: u64,
    since_yield: u64,
    slice_at: Instant,
}

impl SpendIndex {
    pub fn new(cache: impl Into<PathBuf>) -> Self {
        Self::with_options(Paths::from_env(), cache, 4, Box::new(|| {}))
    }

    pub fn with_options(
        paths: Paths,
        cache: impl Into<PathBuf>,
        pause_ms: u64,
        pulse: Box<dyn FnMut() + Send>,
    ) -> Self {
        let cache_str = cache.into().to_string_lossy().into_owned();
        Self {
            paths,
            cache: cache_str,
            pause_ms,
            pulse,
            previous: OrderedMap::new(),
            loaded: false,
            buf: vec![0u8; CHUNK],
            bytes_read: 0,
            since_yield: 0,
            slice_at: Instant::now(),
        }
    }

    pub fn set_pulse(&mut self, pulse: Box<dyn FnMut() + Send>) {
        self.pulse = pulse;
    }

    async fn yield_work(&mut self, bytes: u64) {
        self.since_yield += bytes;
        if self.since_yield >= (8 * CHUNK) as u64
            || self.slice_at.elapsed() >= Duration::from_millis(100)
        {
            (self.pulse)();
            if self.pause_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.pause_ms)).await;
            } else {
                tokio::task::yield_now().await;
            }
            self.since_yield = 0;
            self.slice_at = Instant::now();
        }
    }

    async fn scan_file(&mut self, path: &str, header_only: bool) -> Option<FileIndex> {
        let opened = open_regular(path).ok()?;
        let size = opened.size;
        let stamp = opened.stamp.clone();
        if let Some(old) = self.previous.get(&path.to_string())
            && old.stamp == stamp {
                return Some(old.clone());
            }
        if size == 0 || size > MAX_FILE || self.bytes_read >= MAX_BYTES {
            return None;
        }

        // An append-sized change can also rewrite any old byte. Replay changed files
        // in full rather than trusting partial prefix hashes.
        let mut ix = FileIndex {
            stamp,
            session: String::new(),
            parent: None,
            rows: Arc::new(Vec::new()),
            missing: 0,
            partial: false,
        };
        let mut line_buf: Vec<u8> = Vec::new();
        let mut len = 0usize;
        let limit = if header_only { size.min(4096) } else { size };
        let mut pos = 0u64;

        while pos < limit {
            let remaining = limit - pos;
            let budget = MAX_BYTES.saturating_sub(self.bytes_read);
            let want = (CHUNK as u64).min(remaining).min(budget) as usize;
            if want == 0 {
                return None;
            }
            let n = opened.file.read_at(&mut self.buf[..want], pos).ok()?;
            if n == 0 {
                return None;
            }
            pos += n as u64;
            self.bytes_read += n as u64;

            let mut from = 0usize;
            while from < n {
                let slice = &self.buf[from..n];
                let nl_rel = slice.iter().position(|&b| b == b'\n');
                let end = match nl_rel {
                    Some(rel) => from + rel,
                    None => n,
                };
                let piece = &self.buf[from..end];
                len += piece.len();
                if nl_rel.is_some() {
                    if len > MAX_LINE {
                        ix.missing += 1;
                    } else if len > 0 {
                        if !line_buf.is_empty() {
                            line_buf.extend_from_slice(piece);
                            if !(line_buf.len() == 1 && line_buf[0] == b'\r') {
                                process_row(&mut ix, &line_buf, path);
                            }
                        } else if !(len == 1 && piece[0] == b'\r') {
                            process_row(&mut ix, piece, path);
                        }
                    }
                    if ix.session.is_empty() {
                        return None;
                    }
                    if header_only {
                        return Some(ix);
                    }
                    line_buf.clear();
                    len = 0;
                } else if len <= MAX_LINE {
                    line_buf.extend_from_slice(piece);
                } else {
                    line_buf.clear();
                }
                from = end + 1;
            }
            self.yield_work(n as u64).await;
        }

        if header_only {
            return None;
        }
        drop(opened.file);

        // Check the path, not just the open descriptor: rotation can leave that descriptor
        // on a clean but obsolete inode. Don't publish a concurrently changed snapshot.
        let after = fs::symlink_metadata(path).ok()?;
        if ix.session.is_empty()
            || !after.file_type().is_file()
            || after.dev() != opened.dev
            || after.ino() != opened.ino
            || meta_ctime_ns(&after) != opened.ctime_ns
            || meta_mtime_ns(&after) != opened.mtime_ns
            || after.size() != opened.size
        {
            return None;
        }

        if len > 0 && len <= MAX_LINE {
            // Imported JSONL need not end with a newline. A syntactically unfinished
            // tail is pending, not a free or corrupt priced call.
            if serde_json::from_slice::<Value>(&line_buf).is_ok() {
                process_row(&mut ix, &line_buf, path);
            } else {
                ix.partial = true;
            }
        } else if len > 0 {
            ix.partial = true;
        }

        Some(ix)
    }

    pub async fn scan(&mut self, agents: &[SpendOwner]) -> IndexedSpend {
        self.bytes_read = 0;
        self.since_yield = 0;
        self.slice_at = Instant::now();

        let cache_dir = posix_dirname(&self.cache);
        let private_cache = safe_dir(&cache_dir, true);

        if !self.loaded {
            self.loaded = true;
            if private_cache
                && let Ok(bytes) = read_fd::<fn(u64) -> io::Result<()>>(&self.cache, MAX_CACHE, true, None)
                    && let Some(loaded_map) = validate_cache_v3(&bytes) {
                        self.previous = loaded_map;
                    }
        }

        let mut missing = 0usize;
        let mut pending = 0usize;
        let mut seen_names = 0usize;
        let mut total_rows = 0usize;

        let mut next: OrderedMap<String, FileIndex> = OrderedMap::new();
        let mut roots: OrderedMap<String, Input<'_>> = OrderedMap::new();
        let mut stale: HashSet<String> = HashSet::new();
        let mut dirs: OrderedMap<String, Option<String>> = OrderedMap::new();
        let mut aliases: HashMap<String, String> = HashMap::new();

        for owner in agents.iter().take(MAX_DOCS) {
            let Some(sf) = owner.session_file.as_deref() else {
                missing += 1;
                continue;
            };
            if !is_valid_name(&owner.name) || sf.is_empty() || sf.len() > 4096 || sf.contains('\0')
            {
                missing += 1;
                continue;
            }
            let path = lexical_resolve(None, sf);
            let dir_raw = self.paths.session_dir(&owner.name).to_string_lossy().into_owned();
            let dir = lexical_resolve(None, &dir_raw);
            if !roots.contains_key(&path) || owner.node.is_none() {
                roots.insert(
                    path.clone(),
                    Input {
                        owner: Some(owner),
                    },
                );
            }
            if let (Some(node), Some(sp)) = (owner.node.as_deref(), owner.source_path.as_deref())
                && sp.starts_with('/') && sp.len() <= 4096 {
                    aliases.insert(format!("{node}\0{}", lexical_resolve(None, sp)), path.clone());
                }
            if posix_dirname(&path) == dir {
                dirs.insert(dir, owner.node.clone());
            }
        }
        missing += agents.len().saturating_sub(MAX_DOCS);

        let root_paths: Vec<String> = roots.keys().cloned().collect();
        for path in root_paths {
            self.track_file(
                &path,
                &mut next,
                &mut stale,
                &mut missing,
                &mut pending,
                &mut total_rows,
            )
            .await;
        }

        let mut files: OrderedMap<String, String> = OrderedMap::new();
        let mut meta_paths: OrderedMap<String, Option<String>> = OrderedMap::new();

        let dir_keys: Vec<String> = dirs.keys().cloned().collect();
        for dir in &dir_keys {
            let names = bounded_read_dir(dir, false, false, &mut seen_names, &mut missing, &mut || {});
            for name in names {
                let path = posix_join(dir, &name);
                if roots.contains_key(&path) || !name.ends_with(".jsonl") {
                    continue;
                }
                self.yield_work(0).await;
                if let Some(h) = self.scan_file(&path, true).await
                    && let Some(parent) = h.parent {
                        files.insert(path, parent);
                    }
            }
        }

        let mut artifact_dirs = dirs.clone();
        let mut plugin_nodes: HashMap<String, Option<String>> = HashMap::new();

        let mut known: HashSet<String> = next.values().map(|f| f.session.clone()).collect();
        loop {
            let mut changed = false;
            let file_keys: Vec<String> = files.keys().cloned().collect();
            for path in file_keys {
                let Some(item_parent) = files.get(&path).cloned() else {
                    continue;
                };
                let node = node_of(&path, &roots, &plugin_nodes, &dirs);
                let parent = parent_of(
                    Some(&item_parent),
                    node.as_deref(),
                    &aliases,
                    &roots,
                    &plugin_nodes,
                    &dirs,
                    &next,
                );
                let Some(p) = parent else {
                    continue;
                };
                if !known.contains(&p) {
                    continue;
                }
                files.remove(&path);
                self.track_file(
                    &path,
                    &mut next,
                    &mut stale,
                    &mut missing,
                    &mut pending,
                    &mut total_rows,
                )
                .await;
                if let Some(f) = next.get(&path) {
                    known.insert(f.session.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let mut plugin_runs: HashMap<String, Vec<PluginChild>> = HashMap::new();
        let mut located_children: HashSet<String> = HashSet::new();
        let mut child_parent: HashMap<String, String> = HashMap::new();
        let mut uncertain_runs: HashSet<String> = HashSet::new();
        let mut uncertain_parents: HashSet<String> = HashSet::new();
        let mut examined: HashSet<String> = HashSet::new();

        let initial_discover: Vec<(String, String)> = next
            .iter()
            .filter(|(path, _)| dirs.contains_key(&posix_dirname(path)))
            .map(|(path, f)| (path.clone(), f.session.clone()))
            .collect();

        for (path, session) in initial_discover {
            let mut ctx = DiscoverCtx {
                roots: &roots,
                dirs: &dirs,
                aliases: &aliases,
                next: &mut next,
                stale: &mut stale,
                known: &mut known,
                artifact_dirs: &mut artifact_dirs,
                plugin_nodes: &mut plugin_nodes,
                plugin_runs: &mut plugin_runs,
                located_children: &mut located_children,
                child_parent: &mut child_parent,
                uncertain_runs: &mut uncertain_runs,
                uncertain_parents: &mut uncertain_parents,
                examined: &mut examined,
                seen_names: &mut seen_names,
                missing: &mut missing,
                pending: &mut pending,
                total_rows: &mut total_rows,
            };
            self.discover(&path, &session, 0, &mut ctx).await;
        }

        let artifact_list: Vec<(String, Option<String>)> = artifact_dirs
            .iter()
            .map(|(d, n)| (d.clone(), n.clone()))
            .collect();
        for (dir, node) in artifact_list {
            let artifact = posix_join(&dir, "subagent-artifacts");
            let names = bounded_read_dir(
                &artifact,
                true,
                false,
                &mut seen_names,
                &mut missing,
                &mut || {},
            );
            for name in names {
                if name.ends_with("_meta.json") {
                    if meta_paths.len() >= MAX_DOCS {
                        missing += 1;
                        break;
                    }
                    meta_paths.insert(posix_join(&artifact, &name), node.clone());
                }
            }
        }

        let mut manifests: OrderedMap<String, Manifest> = OrderedMap::new();
        let meta_entries: Vec<(String, Option<String>)> = meta_paths
            .iter()
            .map(|(p, n)| (p.clone(), n.clone()))
            .collect();
        for (path, node) in meta_entries {
            self.yield_work(0).await;
            let mut bytes_read = self.bytes_read;
            let parsed = json_fd(
                &path,
                256 * 1024,
                false,
                Some(|size: u64| {
                    if bytes_read + size > MAX_BYTES {
                        return Err(io::Error::other("metadata budget"));
                    }
                    bytes_read += size;
                    Ok(())
                }),
            );
            self.bytes_read = bytes_read;
            let Ok(m_val) = parsed else {
                missing += 1;
                continue;
            };
            let Some(m) = m_val.as_object() else {
                missing += 1;
                continue;
            };
            let name = posix_basename(&path);
            let parent_raw = m.get("parentSessionId").and_then(Value::as_str);
            let run_id = m.get("runId").and_then(Value::as_str);
            let (Some(parent_raw), Some(run_id)) = (parent_raw, run_id) else {
                missing += 1;
                continue;
            };
            if !valid_id(parent_raw)
                || !valid_id(run_id)
                || !name.starts_with(&format!("{run_id}_"))
            {
                missing += 1;
                continue;
            }
            let parent = parent_raw.to_ascii_lowercase();
            if !known.contains(&parent) {
                continue;
            }
            let cost_val = m
                .get("usage")
                .and_then(Value::as_object)
                .and_then(|u| u.get("cost"));
            let Some(cost) = json_usd(cost_val) else {
                missing += 1;
                continue;
            };
            let uuid = m
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .map(|s| s.to_ascii_lowercase());
            let file = m
                .get("sessionFile")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 4096);
            let observed = file.and_then(|f| {
                if let Some(n) = node.as_deref() {
                    aliases
                        .get(&format!("{n}\0{f}"))
                        .and_then(|mapped| next.get(mapped))
                        .map(|fi| fi.session.clone())
                } else {
                    next.get(&f.to_string()).map(|fi| fi.session.clone())
                }
            });
            let declared = uuid.clone().or_else(|| observed.clone());
            let at = valid_count(m.get("timestamp")).unwrap_or(0);
            let agent = m
                .get("agent")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 128);
            let prefix = agent.map(|a| format!("{run_id}_{}", sanitize_agent(a)));
            let suffix = match prefix.as_deref() {
                Some(pref) => name.strip_prefix(pref).unwrap_or(""),
                None => "",
            };
            let index = if suffix == "_meta.json" {
                Some(0u32)
            } else {
                ordinal_re()
                    .captures(suffix)
                    .and_then(|c| c.get(1))
                    .and_then(|m| m.as_str().parse::<u32>().ok())
            };
            if declared.is_none() && (agent.is_none() || index.is_none()) {
                missing += 1;
                continue;
            }
            let key = match index {
                None => serde_json::to_string(&(&parent, run_id, ("explicit", name))).unwrap(),
                Some(idx) => {
                    serde_json::to_string(&(&parent, run_id, (agent, idx))).unwrap()
                }
            };
            let old = manifests.get(&key).cloned();
            let conflict = old.as_ref().is_some_and(|o| o.conflict)
                || (uuid.is_some() && observed.is_some() && uuid != observed)
                || (old
                    .as_ref()
                    .and_then(|o| o.child.as_ref())
                    .is_some()
                    && declared.is_some()
                    && old.as_ref().and_then(|o| o.child.as_ref()) != declared.as_ref());
            if (conflict && !old.as_ref().is_some_and(|o| o.conflict))
                || old.as_ref().is_some_and(|o| {
                    o.usd != cost || (o.at != 0 && at != 0 && o.at != at)
                })
            {
                missing += 1;
            }
            let merged = Manifest {
                parent,
                run: run_id.to_string(),
                index,
                child: old.as_ref().and_then(|o| o.child.clone()).or(declared),
                usd: old.as_ref().map_or(cost, |o| o.usd.min(cost)),
                at: old.as_ref().map_or(at, |o| o.at.max(at)),
                conflict,
            };
            manifests.insert(key, merged);
        }

        let mut sessions_map: OrderedMap<String, NativeSession> = OrderedMap::new();
        let next_entries: Vec<(String, FileIndex)> =
            next.iter().map(|(p, f)| (p.clone(), f.clone())).collect();
        for (path, f) in next_entries {
            let node = node_of(&path, &roots, &plugin_nodes, &dirs);
            let current = NativeSession {
                path: path.clone(),
                local: node.is_none(),
                stale: stale.contains(&path),
                parent: parent_of(
                    f.parent.as_deref(),
                    node.as_deref(),
                    &aliases,
                    &roots,
                    &plugin_nodes,
                    &dirs,
                    &next,
                ),
                rows: f.rows,
            };
            if let Some(old) = sessions_map.get(&f.session).cloned() {
                let sel = select_history(&old, &current);
                if sel.conflict && old.local == current.local {
                    missing += 1;
                }
                sessions_map.insert(f.session, sel.winner);
            } else {
                sessions_map.insert(f.session, current);
            }
            self.yield_work(0).await;
        }

        let sessions_vec: Vec<(String, NativeSession)> = sessions_map
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let native = native_charges(&sessions_vec);
        let mut total = native.usd;

        // Who each session belongs to: a worker's own session (its root file, or another file in
        // its session dir), a child it launched (walk child -> launching session), or a fork
        // (walk parentSession). `true` = reached through a child link: subagent spend.
        let mut root_owner: HashMap<String, String> = HashMap::new();
        let mut dir_owner: HashMap<String, String> = HashMap::new();
        for (path, input) in roots.iter() {
            let Some(owner) = input.owner else { continue };
            if let Some(f) = next.get(path) {
                root_owner.entry(f.session.clone()).or_insert_with(|| owner.name.clone());
            }
            let dir = lexical_resolve(None, &self.paths.session_dir(&owner.name).to_string_lossy());
            if posix_dirname(path) == dir {
                dir_owner.entry(dir).or_insert_with(|| owner.name.clone());
            }
        }
        let owner_of = |session: &str| -> Option<(String, bool)> {
            let mut cur = session.to_string();
            let mut sub = false;
            for _ in 0..64 {
                if let Some(p) = child_parent.get(&cur) {
                    sub = true;
                    cur = p.clone();
                    continue;
                }
                if let Some(o) = root_owner.get(&cur) {
                    return Some((o.clone(), sub));
                }
                let s = sessions_map.get(&cur)?;
                if let Some(o) = dir_owner.get(&posix_dirname(&s.path)) {
                    return Some((o.clone(), sub));
                }
                cur = s.parent.clone()?;
            }
            None
        };
        let mut owners: BTreeMap<String, OwnerSpend> = BTreeMap::new();
        let mut credit = |owner: Option<(String, bool)>, usd: f64, force_sub: bool| {
            if let Some((name, sub)) = owner {
                let e = owners.entry(name).or_default();
                if sub || force_sub { e.subagents += usd } else { e.own += usd }
            }
        };
        let mut by_session: Vec<(&String, &f64)> = native.by_session.iter().collect();
        by_session.sort_by(|a, b| a.0.cmp(b.0)); // deterministic float sums
        for (sid, &usd) in by_session {
            credit(owner_of(sid), usd, false);
        }
        missing += native.missing;

        let unlocated_parents: HashSet<String> = sessions_map
            .iter()
            .filter_map(|(sid, s)| {
                if !located_children.contains(sid) {
                    s.parent.clone()
                } else {
                    None
                }
            })
            .collect();

        let managed_ids: HashSet<String> = roots
            .iter()
            .filter_map(|(path, input)| {
                let f = next.get(path)?;
                let owner = input.owner?;
                let dir_raw = self.paths.session_dir(&owner.name).to_string_lossy().into_owned();
                let managed_dir = lexical_resolve(None, &dir_raw);
                let in_managed_dir = posix_dirname(path) == managed_dir;
                let source_ok = owner.node.is_none()
                    || owner.source_path.is_none()
                    || owner.source_path.as_deref().is_some_and(|src| {
                        posix_dirname(src).ends_with(&format!("/agents/{}/session", owner.name))
                    });
                if in_managed_dir && source_ok {
                    Some(f.session.clone())
                } else {
                    None
                }
            })
            .collect();

        let unlocated_adoption = roots.keys().any(|path| {
            let Some(f) = next.get(path) else {
                return false;
            };
            !managed_ids.contains(&f.session)
                && !located_children.contains(&f.session)
                && sessions_map
                    .get(&f.session)
                    .and_then(|s| s.parent.as_ref())
                    .is_none()
                && native.assistant.get(&f.session).copied().unwrap_or(0.0) > 0.0
        });

        let mut manifest_run_count: HashMap<String, usize> = HashMap::new();
        for m in manifests.values() {
            let key = format!("{}:{}", m.parent, m.run);
            *manifest_run_count.entry(key).or_insert(0) += 1;
        }

        let mut linked: OrderedMap<String, f64> = OrderedMap::new();
        let mut linked_parent: HashMap<String, String> = HashMap::new();
        for m in manifests.values() {
            let key = format!("{}:{}", m.parent, m.run);
            let candidates = plugin_runs.get(&key).map(Vec::as_slice).unwrap_or(&[]);
            let by_index: Vec<&PluginChild> = match m.index {
                None => Vec::new(),
                Some(idx) => candidates
                    .iter()
                    .filter(|c| c.index == Some(idx))
                    .collect(),
            };
            let sole = if candidates.len() == 1 && manifest_run_count.get(&key).copied() == Some(1) {
                Some(&candidates[0])
            } else {
                None
            };
            let matched: Option<String> = if uncertain_runs.contains(&key) {
                None
            } else if by_index.len() == 1 {
                Some(by_index[0].session.clone())
            } else if let Some(s) = sole {
                if s.index.is_none() || m.index.is_none() {
                    Some(s.session.clone())
                } else {
                    None
                }
            } else {
                None
            };

            if m.conflict {
                continue;
            }
            if m.child.is_some() && matched.is_some() && m.child != matched {
                missing += 1;
                continue;
            }
            let child = m.child.clone().or(matched);
            if let Some(child_id) = child {
                if m.child.is_none() && by_index.len() > 1 {
                    missing += 1;
                    continue;
                }
                let prev = linked.get(&child_id).copied();
                if prev.is_some() {
                    missing += 1;
                }
                linked_parent.entry(child_id.clone()).or_insert_with(|| m.parent.clone());
                linked.insert(child_id, prev.unwrap_or(0.0).max(m.usd));
            } else if !candidates.is_empty()
                || uncertain_runs.contains(&key)
                || uncertain_parents.contains(&m.parent)
                || unlocated_parents.contains(&m.parent)
                || unlocated_adoption
            {
                missing += 1;
            } else {
                total += m.usd;
                credit(owner_of(&m.parent), m.usd, true);
            }
        }

        for (child, &value) in linked.iter() {
            let Some(s) = sessions_map.get(child) else {
                total += value;
                credit(linked_parent.get(child).and_then(|p| owner_of(p)), value, true);
                continue;
            };
            let recorded = native.assistant.get(child).copied();
            if recorded.is_none() || (recorded.unwrap() - value).abs() > 1e-7 {
                missing += 1;
            }
            // Header-only is not a cost record. For a partially priced or conflicting
            // native history, never add a manifest delta: it may belong to a retained fork.
            if s.parent.is_none() && !s.rows.iter().any(|row| row.3 == ChargeKind::Assistant) {
                total += value;
                credit(linked_parent.get(child).and_then(|p| owner_of(p)), value, true);
            }
        }

        let cache_changed = next.len() != self.previous.len()
            || next
                .iter()
                .any(|(path, f)| self.previous.get(path) != Some(f));
        if private_cache && cache_changed {
            // Streamed to the file, never built in memory (same bytes as the TS writer's
            // `{"files":[...],"v":3}` key order); over MAX_CACHE the write is abandoned.
            #[derive(Serialize)]
            struct Payload<'a> {
                files: Vec<(&'a String, &'a FileIndex)>,
                v: u8,
            }
            let payload = Payload { files: next.iter().collect(), v: 3 };
            if safe_dir(&cache_dir, true) {
                    let tmp = posix_join(
                        &cache_dir,
                        &format!(".{}.{}.tmp", posix_basename(&self.cache), random_hex(16)),
                    );
                    let write_res = (|| -> io::Result<()> {
                        let f = OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .custom_flags(libc::O_NOFOLLOW)
                            .open(&tmp)?;
                        let mut w = Capped { out: io::BufWriter::with_capacity(1 << 16, f), left: MAX_CACHE };
                        serde_json::to_writer(&mut w, &payload).map_err(io::Error::other)?;
                        w.out.into_inner().map_err(|e| e.into_error())?;
                        fs::rename(&tmp, &self.cache)?;
                        Ok(())
                    })();
                    if write_res.is_err() {
                        let _ = fs::remove_file(&tmp);
                    }
                }
        }

        self.previous = next;
        IndexedSpend {
            usd: total,
            missing,
            pending,
            stale_inputs: stale.len(),
            mirrors: agents.iter().filter(|a| a.node.is_some()).count(),
            offline: agents
                .iter()
                .filter(|a| a.node.is_some() && a.offline == Some(true))
                .count(),
            at: now_ms(),
            owners,
        }
    }

    async fn track_file(
        &mut self,
        path: &str,
        next: &mut OrderedMap<String, FileIndex>,
        stale: &mut HashSet<String>,
        missing: &mut usize,
        pending: &mut usize,
        total_rows: &mut usize,
    ) {
        self.yield_work(0).await;
        if next.len() >= MAX_DOCS || *total_rows >= MAX_ROWS {
            *missing += 1;
            return;
        }
        let mut file = self.scan_file(path, false).await;
        if file.is_none() {
            *missing += 1;
            if let Some(old) = self.previous.get(&path.to_string()).cloned()
                && let Ok(opened) = open_regular(path) {
                    let cur_prefix = format!("{}:{}", opened.dev, opened.ino);
                    let old_prefix: String = old
                        .stamp
                        .split(':')
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(":");
                    if cur_prefix == old_prefix {
                        file = Some(old);
                        stale.insert(path.to_string());
                    }
                }
        }
        let Some(f) = file else {
            return;
        };
        if *total_rows + f.rows.len() > MAX_ROWS {
            *missing += 1;
            return;
        }
        *total_rows += f.rows.len();
        *missing += f.missing;
        if f.partial {
            *pending += 1;
        }
        next.insert(path.to_string(), f);
    }

    fn discover<'a, 'b>(
        &'a mut self,
        parent_path: &'a str,
        parent_session: &'a str,
        depth: usize,
        ctx: &'a mut DiscoverCtx<'b>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if ctx.examined.contains(parent_path) {
                return;
            }
            ctx.examined.insert(parent_path.to_string());
            let base = posix_basename(parent_path);
            let stem_name = base.strip_suffix(".jsonl").unwrap_or(base);
            let stem = posix_join(&posix_dirname(parent_path), stem_name);
            let node = node_of(parent_path, ctx.roots, ctx.plugin_nodes, ctx.dirs);

            if !path_present(&stem, ctx.missing) {
                return;
            }
            if depth >= 4 || !safe_dir(&stem, false) {
                *ctx.missing += 1;
                ctx.uncertain_parents.insert(parent_session.to_string());
                return;
            }

            let runs = {
                let mut parent_gap = || {
                    ctx.uncertain_parents.insert(parent_session.to_string());
                };
                bounded_read_dir(
                    &stem,
                    false,
                    true,
                    ctx.seen_names,
                    ctx.missing,
                    &mut parent_gap,
                )
            };

            for run in runs {
                if run == "forks" || !valid_id(&run) {
                    continue;
                }
                let run_dir = posix_join(&stem, &run);
                let run_key = format!("{parent_session}:{run}");
                let subdirs = {
                    let mut run_gap = || {
                        ctx.uncertain_runs.insert(run_key.clone());
                    };
                    bounded_read_dir(
                        &run_dir,
                        false,
                        true,
                        ctx.seen_names,
                        ctx.missing,
                        &mut run_gap,
                    )
                };
                for directory in subdirs {
                    let Some(caps) = run_slot_re().captures(&directory) else {
                        continue;
                    };
                    let idx: u32 = match caps[1].parse() {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let dir = posix_join(&run_dir, &directory);
                    if !safe_dir(&dir, false) {
                        *ctx.missing += 1;
                        ctx.uncertain_runs.insert(run_key.clone());
                        continue;
                    }
                    let child_path = posix_join(&dir, "session.jsonl");
                    if path_present(&child_path, ctx.missing) {
                        self.discover_child(
                            &child_path,
                            parent_session,
                            &run,
                            Some(idx),
                            false,
                            node.clone(),
                            depth,
                            ctx,
                        )
                        .await;
                    }
                }
            }

            let forks_dir = posix_join(&stem, "forks");
            let fork_runs = {
                let mut parent_gap = || {
                    ctx.uncertain_parents.insert(parent_session.to_string());
                };
                bounded_read_dir(
                    &forks_dir,
                    true,
                    true,
                    ctx.seen_names,
                    ctx.missing,
                    &mut parent_gap,
                )
            };
            for run in fork_runs {
                if !valid_id(&run) {
                    continue;
                }
                let run_dir = posix_join(&forks_dir, &run);
                let run_key = format!("{parent_session}:{run}");
                let entries = {
                    let mut run_gap = || {
                        ctx.uncertain_runs.insert(run_key.clone());
                    };
                    bounded_read_dir(
                        &run_dir,
                        false,
                        false,
                        ctx.seen_names,
                        ctx.missing,
                        &mut run_gap,
                    )
                };
                for name in entries {
                    if name.ends_with(".jsonl") {
                        let child_path = posix_join(&run_dir, &name);
                        self.discover_child(
                            &child_path,
                            parent_session,
                            &run,
                            None,
                            true,
                            node.clone(),
                            depth,
                            ctx,
                        )
                        .await;
                    }
                }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn discover_child<'a, 'b>(
        &'a mut self,
        path: &str,
        parent: &str,
        run: &str,
        index: Option<u32>,
        fork: bool,
        node: Option<String>,
        depth: usize,
        ctx: &'a mut DiscoverCtx<'b>,
    ) {
        let key = format!("{parent}:{run}");
        ctx.plugin_nodes.insert(path.to_string(), node.clone());
        if !ctx.next.contains_key(&path.to_string()) {
            self.track_file(
                path,
                ctx.next,
                ctx.stale,
                ctx.missing,
                ctx.pending,
                ctx.total_rows,
            )
            .await;
        }
        let Some(f) = ctx.next.get(&path.to_string()).cloned() else {
            ctx.uncertain_runs.insert(key);
            return;
        };
        let resolved_parent = parent_of(
            f.parent.as_deref(),
            node.as_deref(),
            ctx.aliases,
            ctx.roots,
            ctx.plugin_nodes,
            ctx.dirs,
            ctx.next,
        );
        if f.session == parent || (fork && resolved_parent.as_deref() != Some(parent)) {
            *ctx.missing += 1;
            ctx.uncertain_runs.insert(key);
            if !ctx.roots.contains_key(&path.to_string()) {
                ctx.next.remove(&path.to_string());
            }
            return;
        }
        ctx.located_children.insert(f.session.clone());
        ctx.child_parent.entry(f.session.clone()).or_insert_with(|| parent.to_string());
        let set = ctx.plugin_runs.entry(key).or_default();
        if !set.iter().any(|x| x.session == f.session && x.index == index) {
            set.push(PluginChild {
                session: f.session.clone(),
                index,
            });
        }
        ctx.known.insert(f.session.clone());
        ctx.artifact_dirs.insert(posix_dirname(path), node);
        self.discover(path, &f.session, depth + 1, ctx).await;
    }
}

struct DiscoverCtx<'a> {
    roots: &'a OrderedMap<String, Input<'a>>,
    dirs: &'a OrderedMap<String, Option<String>>,
    aliases: &'a HashMap<String, String>,
    next: &'a mut OrderedMap<String, FileIndex>,
    stale: &'a mut HashSet<String>,
    known: &'a mut HashSet<String>,
    artifact_dirs: &'a mut OrderedMap<String, Option<String>>,
    plugin_nodes: &'a mut HashMap<String, Option<String>>,
    plugin_runs: &'a mut HashMap<String, Vec<PluginChild>>,
    located_children: &'a mut HashSet<String>,
    /// Located child session -> the session that launched it.
    child_parent: &'a mut HashMap<String, String>,
    uncertain_runs: &'a mut HashSet<String>,
    uncertain_parents: &'a mut HashSet<String>,
    examined: &'a mut HashSet<String>,
    seen_names: &'a mut usize,
    missing: &'a mut usize,
    pending: &'a mut usize,
    total_rows: &'a mut usize,
}

fn path_present(path: &str, missing: &mut usize) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                *missing += 1;
            }
            false
        }
    }
}

fn bounded_read_dir<F>(
    dir: &str,
    optional: bool,
    directories: bool,
    seen_names: &mut usize,
    missing: &mut usize,
    gap: &mut F,
) -> Vec<String>
where
    F: FnMut(),
{
    let mut out = Vec::new();
    let st = match fs::symlink_metadata(dir) {
        Ok(s) => s,
        Err(e) => {
            if !optional || e.kind() != io::ErrorKind::NotFound {
                *missing += 1;
                gap();
            }
            return out;
        }
    };
    if !st.file_type().is_dir() {
        *missing += 1;
        gap();
        return out;
    }
    let rd = match fs::read_dir(Path::new(dir)) {
        Ok(r) => r,
        Err(e) => {
            if !optional || e.kind() != io::ErrorKind::NotFound {
                *missing += 1;
                gap();
            }
            return out;
        }
    };
    for entry_res in rd {
        let Ok(entry) = entry_res else {
            *missing += 1;
            gap();
            return out;
        };
        *seen_names += 1;
        if *seen_names > MAX_NAMES {
            if *seen_names == MAX_NAMES + 1 {
                *missing += 1;
            }
            gap();
            return out;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let keep = if directories {
            ft.is_dir() || ft.is_symlink()
        } else {
            ft.is_file() || ft.is_symlink()
        };
        if keep
            && let Ok(name) = entry.file_name().into_string() {
                out.push(name);
            }
    }
    out
}

fn node_of(
    path: &str,
    roots: &OrderedMap<String, Input<'_>>,
    plugin_nodes: &HashMap<String, Option<String>>,
    dirs: &OrderedMap<String, Option<String>>,
) -> Option<String> {
    if let Some(n) = roots
        .get(&path.to_string())
        .and_then(|i| i.owner)
        .and_then(|o| o.node.as_ref())
    {
        return Some(n.clone());
    }
    if let Some(Some(n)) = plugin_nodes.get(path) {
        return Some(n.clone());
    }
    let dir = posix_dirname(path);
    dirs.get(&dir).and_then(|v| v.clone())
}

fn parent_of(
    parent: Option<&str>,
    node: Option<&str>,
    aliases: &HashMap<String, String>,
    roots: &OrderedMap<String, Input<'_>>,
    plugin_nodes: &HashMap<String, Option<String>>,
    dirs: &OrderedMap<String, Option<String>>,
    next: &OrderedMap<String, FileIndex>,
) -> Option<String> {
    let parent = parent.filter(|p| !p.is_empty())?;
    let resolved_path: Option<String> = if let Some(n) = node {
        aliases.get(&format!("{n}\0{parent}")).cloned().or_else(|| {
            if node_of(parent, roots, plugin_nodes, dirs).as_deref() == Some(n) {
                Some(parent.to_string())
            } else {
                None
            }
        })
    } else {
        Some(parent.to_string())
    };
    if let Some(p) = resolved_path
        && let Some(fi) = next.get(&p) {
            return Some(fi.session.clone());
        }
    remote_id(parent).or_else(|| Some(parent.to_string()))
}

fn validate_cache_v3(bytes: &[u8]) -> Option<OrderedMap<String, FileIndex>> {
    let cache: CacheV3 = serde_json::from_slice(bytes).ok()?;
    if cache.v != 3 || cache.files.len() > MAX_DOCS {
        return None;
    }
    let mut map = OrderedMap::new();
    let mut total_rows = 0usize;
    for (path, entry) in cache.files {
        if path.len() > 4096 || path.contains('\0') || lexical_resolve(None, &path) != path {
            return None;
        }
        let fi = parse_cache_entry(entry)?;
        total_rows += fi.rows.len();
        if total_rows > MAX_ROWS {
            return None;
        }
        map.insert(path, fi);
    }
    Some(map)
}

/// A writer that fails once more than `left` bytes went through it.
struct Capped<W: Write> {
    out: W,
    left: u64,
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.left {
            return Err(io::Error::other("spend cache over MAX_CACHE"));
        }
        let n = self.out.write(buf)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

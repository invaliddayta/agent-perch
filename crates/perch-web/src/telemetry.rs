//! Hardware telemetry archive writer (`web/telemetry.ts`): one "on" row per host per 30 s
//! bucket plus every offline transition, in `<root>/<host>/<YYYY-MM-DD>.jsonl` (dirs exactly
//! 0700, files 0600, owned by us, `O_NOFOLLOW`); once a UTC day older days are gzipped
//! atomically, and a late sample for a rotated day is added as a new gzip member.
//! Serialised on one thread with a 128-entry backlog; never blocks the caller.

use flate2::write::GzEncoder;
use flate2::Compression;
use perch_core::fs_util::{fill_random, to_hex};
use perch_core::paths::Paths;
use perch_core::telemetry::{day_of, is_valid_telemetry_host, parse_day_file, TelemetryRow};
use perch_types::{Hw, NodeState};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const STEP: u64 = 30_000;

struct Job {
    host: String,
    state: NodeState,
    hw: Option<Hw>,
    now: u64,
}

pub struct Archive {
    tx: SyncSender<Job>,
    warned: Arc<AtomicBool>,
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

fn warn(warned: &AtomicBool, e: &io::Error) {
    if !warned.swap(true, Ordering::Relaxed) {
        let code = e.raw_os_error().map(|c| format!("os error {c}")).unwrap_or_else(|| "invalid data, settings or permissions".into());
        eprintln!("perch telemetry: archive I/O failed ({code})");
    }
}

impl Archive {
    pub fn new(paths: Paths, root: PathBuf) -> Self {
        let (tx, rx) = sync_channel::<Job>(128);
        let warned = Arc::new(AtomicBool::new(false));
        let w = warned.clone();
        std::thread::Builder::new()
            .name("perch-telemetry".into())
            .spawn(move || {
                let mut st = Writer { paths, root, last: HashMap::new(), rotated: String::new() };
                while let Ok(job) = rx.recv() {
                    match st.write(job) {
                        Ok(()) => w.store(false, Ordering::Relaxed),
                        Err(e) => warn(&w, &e),
                    }
                }
            })
            .expect("telemetry thread");
        Self { tx, warned }
    }

    /// `archiveTelemetry()`: throttle online samples by receipt time; keep offline transitions.
    pub fn archive(&self, host: &str, state: NodeState, hw: Option<Hw>, now: u64) {
        if !wanted(host, state, hw.as_ref()) {
            return;
        }
        if let Err(TrySendError::Full(_)) = self.tx.try_send(Job { host: host.to_string(), state, hw, now }) {
            warn(&self.warned, &io::Error::other("archive backlog full"));
        }
    }
}

/// An online sample needs its Hw; never a cached one on failure.
fn wanted(host: &str, state: NodeState, hw: Option<&Hw>) -> bool {
    is_valid_telemetry_host(host) && (state != NodeState::On || hw.is_some())
}

struct Writer {
    paths: Paths,
    root: PathBuf,
    last: HashMap<String, (u64, NodeState)>,
    rotated: String,
}

fn private_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let m = fs::symlink_metadata(dir)?;
    if !m.is_dir() || m.mode() & 0o777 != 0o700 || m.uid() != uid() {
        return Err(io::Error::other("directory permissions"));
    }
    Ok(())
}

fn gzip(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut e = GzEncoder::new(Vec::new(), Compression::default());
    e.write_all(bytes)?;
    e.finish()
}

fn replace_gzip(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut r = [0u8; 8];
    fill_random(&mut r);
    let tmp = PathBuf::from(format!("{}.{}.tmp", file.display(), to_hex(&r)));
    let res = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, file)
    })();
    let _ = fs::remove_file(&tmp);
    res
}

fn exists(p: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

impl Writer {
    fn keep(&self) -> io::Result<bool> {
        match fs::read_to_string(self.paths.settings()) {
            Ok(t) => {
                let v: serde_json::Value = serde_json::from_str(&t).map_err(io::Error::other)?;
                Ok(v.get("telemetry").and_then(|t| t.get("keep")) != Some(&serde_json::Value::Bool(false)))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e),
        }
    }

    fn write(&mut self, j: Job) -> io::Result<()> {
        let bucket = j.now / STEP;
        if let Some((b, s)) = self.last.get(&j.host)
            && *s == j.state
            && (j.state != NodeState::On || *b == bucket)
        {
            return Ok(());
        }
        if !self.keep()? {
            return Ok(());
        }
        // As TS: "today" is the day of the sample's receipt time (the caller passes now).
        let today = day_of(j.now);
        let dir = self.root.join(&j.host);
        private_dir(&self.root)?;
        private_dir(&dir)?;
        let row = match (j.state, j.hw) {
            (NodeState::On, Some(hw)) => TelemetryRow::Online { hw, state: NodeState::On },
            (state, _) => TelemetryRow::Offline { host: j.host.clone(), at: j.now, state },
        };
        let at = match &row {
            TelemetryRow::Online { hw, .. } => hw.at,
            TelemetryRow::Offline { at, .. } => *at,
        };
        let day = day_of(at);
        let file = dir.join(format!("{day}.jsonl"));
        // Also rotate inactive hosts. A failure here must not prevent today's append.
        if self.rotated != today {
            self.rotated = today.clone();
            if let Err(e) = self.rotate(&today) {
                eprintln!("perch telemetry: rotation failed ({e})");
            }
        }
        let mut line = serde_json::to_vec(&row).map_err(io::Error::other)?;
        line.push(b'\n');
        append(&file, &line, day < today)?;
        self.last.insert(j.host, (bucket, j.state));
        Ok(())
    }

    fn rotate(&self, today: &str) -> io::Result<()> {
        for h in fs::read_dir(&self.root)?.flatten() {
            let name = h.file_name().to_string_lossy().into_owned();
            if !h.file_type()?.is_dir() || !is_valid_telemetry_host(&name) {
                continue;
            }
            let dir = h.path();
            private_dir(&dir)?;
            for f in fs::read_dir(&dir)?.flatten() {
                let fname = f.file_name().to_string_lossy().into_owned();
                let Some(day) = parse_day_file(&fname) else { continue };
                if !f.file_type()?.is_file() || day.as_str() >= today || !fname.ends_with(".jsonl") {
                    continue;
                }
                let plain = dir.join(&fname);
                let gz = gzip(&fs::read(&plain)?)?;
                replace_gzip(&dir.join(format!("{fname}.gz")), &gz)?;
                fs::remove_file(&plain)?; // never drop the source until the complete gzip is in place
            }
        }
        Ok(())
    }
}

fn append(file: &Path, line: &[u8], past: bool) -> io::Result<()> {
    // A late node sample can land after rotation. Add a gzip member atomically; if a crash left
    // both copies, the plaintext is still authoritative until rotation.
    let zip = PathBuf::from(format!("{}.gz", file.display()));
    if (past || exists(&zip)?) && !exists(file)? {
        let before = match fs::read(&zip) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut all = before;
        all.extend(gzip(line)?);
        return replace_gzip(&zip, &all);
    }
    let mut f = OpenOptions::new().append(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(file)?;
    let m = f.metadata()?;
    if !m.is_file() || m.permissions().mode() & 0o777 != 0o600 || m.uid() != uid() {
        return Err(io::Error::other("file permissions"));
    }
    f.write_all(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::MultiGzDecoder;
    use perch_core::fs_util::now_ms;
    use serde_json::{json, Value};
    use std::io::Read;

    #[test]
    fn rotate_and_late_member() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        let root = t.path().join("tel");
        let mut w = Writer { paths, root: root.clone(), last: HashMap::new(), rotated: String::new() };
        // an old plain day file to be rotated
        private_dir(&root.join("node1")).unwrap();
        fs::write(root.join("node1/2001-01-01.jsonl"), "{\"x\":1}\n").unwrap();
        let now = now_ms();
        w.write(Job { host: "node1".into(), state: NodeState::Off, hw: None, now }).unwrap();
        assert!(!root.join("node1/2001-01-01.jsonl").exists());
        let mut s = String::new();
        MultiGzDecoder::new(fs::File::open(root.join("node1/2001-01-01.jsonl.gz")).unwrap()).read_to_string(&mut s).unwrap();
        assert_eq!(s, "{\"x\":1}\n");
        let today = root.join(format!("node1/{}.jsonl", day_of(now)));
        let text = fs::read_to_string(&today).unwrap();
        assert!(text.contains("\"state\":\"off\"") && text.contains("\"host\":\"node1\""));
        assert_eq!(fs::metadata(&today).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(root.join("node1")).unwrap().permissions().mode() & 0o777, 0o700);
        // same state again: no new row
        w.write(Job { host: "node1".into(), state: NodeState::Off, hw: None, now: now + 1 }).unwrap();
        assert_eq!(fs::read_to_string(&today).unwrap().lines().count(), 1);
        // a late offline row for a rotated day: appended as a gzip member
        append(&root.join("node1/2001-01-01.jsonl"), b"{\"y\":2}\n", true).unwrap();
        let mut s = String::new();
        MultiGzDecoder::new(fs::File::open(root.join("node1/2001-01-01.jsonl.gz")).unwrap()).read_to_string(&mut s).unwrap();
        assert_eq!(s, "{\"x\":1}\n{\"y\":2}\n");
    }

    #[test]
    fn opt_out_and_bad_modes() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        fs::write(paths.settings(), r#"{"telemetry":{"keep":false}}"#).unwrap();
        let root = t.path().join("tel");
        let mut w = Writer { paths: paths.clone(), root: root.clone(), last: HashMap::new(), rotated: String::new() };
        w.write(Job { host: "h".into(), state: NodeState::Off, hw: None, now: now_ms() }).unwrap();
        assert!(!root.exists());
        fs::write(paths.settings(), "{}").unwrap();
        fs::create_dir_all(root.join("h")).unwrap();
        fs::set_permissions(root.join("h"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(w.write(Job { host: "h".into(), state: NodeState::Off, hw: None, now: now_ms() }).is_err());
    }

    // ---- Port of TS `test/telemetry.test.ts`.

    const MIDNIGHT: u64 = 1_795_219_200_000; // 2026-11-21T00:00:00Z

    fn hw(at: u64, host: &str) -> Value {
        json!({ "host": host, "at": at, "model": "CPU, \"example\"", "cpu": 0, "cores": 16, "load": 0.01, "uptime": 100,
            "mem": { "used": 1.0, "total": 32 }, "swap": { "used": 0, "total": 4 }, "temp": { "c": 40, "label": "CPU" },
            "power": { "watts": 10, "label": "System power" }, "gpu": { "name": "GPU", "util": 12, "used": 100, "total": 1000 } })
    }

    fn on(v: &Value) -> Value {
        let mut v = v.clone();
        v["state"] = json!("on");
        v
    }

    /// Numbers as f64, so 0 and 0.0 compare equal (JSON has one number type).
    fn norm(v: &Value) -> Value {
        match v {
            Value::Number(n) => json!(n.as_f64().unwrap()),
            Value::Array(a) => Value::Array(a.iter().map(norm).collect()),
            Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), norm(v))).collect()),
            v => v.clone(),
        }
    }

    fn parse(text: &str) -> Vec<Value> {
        text.lines().filter(|l| !l.trim().is_empty()).map(|l| norm(&serde_json::from_str(l).unwrap())).collect()
    }

    fn rows(v: &[Value]) -> Vec<Value> {
        v.iter().map(norm).collect()
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    /// `archiveTelemetry(host, state, hw, now)`, synchronously.
    fn arch(w: &mut Writer, host: &str, state: NodeState, hw: Option<&Value>, now: u64) {
        let hw: Option<Hw> = hw.map(|v| serde_json::from_value(v.clone()).unwrap());
        if wanted(host, state, hw.as_ref()) {
            let _ = w.write(Job { host: host.into(), state, hw, now });
        }
    }

    fn writer(t: &tempfile::TempDir) -> (Writer, PathBuf, Paths) {
        let paths = Paths::new(t.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        let root = paths.root.join("telemetry");
        (Writer { paths: paths.clone(), root: root.clone(), last: HashMap::new(), rotated: String::new() }, root, paths)
    }

    #[test]
    fn private_jsonl_buckets_gap_row_rotation_and_reads() {
        let t = tempfile::tempdir().unwrap();
        let (mut w, root, _) = writer(&t);
        let dir = root.join("laptop");
        let (yesterday, today) = (dir.join("2026-11-20.jsonl"), dir.join("2026-11-21.jsonl"));
        let first = hw(MIDNIGHT - 90_000, "kernel-host");
        let late = hw(MIDNIGHT - 2_000, "kernel-host");
        let fa = MIDNIGHT - 90_000;
        arch(&mut w, "laptop", NodeState::On, Some(&first), fa);
        arch(&mut w, "laptop", NodeState::On, Some(&hw(fa + 5000, "kernel-host")), fa + 5000);
        arch(&mut w, "laptop", NodeState::Off, Some(&first), MIDNIGHT - 80_000);
        arch(&mut w, "laptop", NodeState::Off, Some(&first), MIDNIGHT - 20_000);
        arch(&mut w, "laptop", NodeState::On, None, MIDNIGHT - 10_000); // no new Hw in the sync reply
        let gap = json!({ "host": "laptop", "at": MIDNIGHT - 80_000, "state": "off" });
        assert_eq!(parse(&fs::read_to_string(&yesterday).unwrap()), rows(&[on(&first), gap.clone()]));
        assert_eq!((mode(&root), mode(&dir), mode(&yesterday)), (0o700, 0o700, 0o600));

        // Midnight rotates even a node that hasn't reported back yet.
        arch(&mut w, "desktop", NodeState::On, Some(&hw(MIDNIGHT, "desktop")), MIDNIGHT);
        let names: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["2026-11-20.jsonl.gz"]);
        assert_eq!(mode(&dir.join("2026-11-20.jsonl.gz")), 0o600);
        arch(&mut w, "laptop", NodeState::On, Some(&late), MIDNIGHT + 1000);
        let next = hw(MIDNIGHT + 30_000, "kernel-host");
        arch(&mut w, "laptop", NodeState::On, Some(&next), MIDNIGHT + 30_000);
        let mut s = String::new();
        MultiGzDecoder::new(fs::File::open(dir.join("2026-11-20.jsonl.gz")).unwrap()).read_to_string(&mut s).unwrap();
        assert_eq!(parse(&s), rows(&[on(&first), gap.clone(), on(&late)]));
        assert_eq!(parse(&fs::read_to_string(&today).unwrap()), rows(&[on(&next)]));

        // `perch telemetry` reads (the CLI is a thin wrapper over these).
        use perch_core::telemetry::{export_telemetry, query_telemetry};
        let found = export_telemetry(&root, "laptop", Some("2026-11-20T23:58:40Z"), Some("2026-11-21"), false).unwrap();
        assert_eq!(parse(&found), rows(&[gap, on(&late)]));
        let flat = export_telemetry(&root, "laptop", Some("2026-11-20T23:58:40Z"), None, true).unwrap();
        let lines: Vec<&str> = flat.trim().split('\n').collect();
        assert!(lines[0].contains("power.watts"));
        let off = lines[1].strip_prefix(&format!("{},laptop,off,", MIDNIGHT - 80_000));
        assert!(off.is_some_and(|rest| rest.chars().all(|c| c == ',')), "{}", lines[1]);
        assert!(lines[2].contains("kernel-host,on,\"CPU, \"\"example\"\"\",0,16"), "{}", lines[2]);
        assert!(query_telemetry(&root, "../laptop", None, None).is_err());
        assert!(query_telemetry(&root, "laptop", Some("2026-02-31"), None).is_err());
    }

    #[test]
    fn disabled_means_no_files_and_archive_stops_without_restart() {
        let t = tempfile::tempdir().unwrap();
        let (mut w, root, paths) = writer(&t);
        let set = |keep: bool| fs::write(paths.settings(), json!({ "telemetry": { "keep": keep } }).to_string()).unwrap();
        set(false);
        arch(&mut w, "disabled", NodeState::On, Some(&hw(MIDNIGHT, "kernel-host")), MIDNIGHT);
        arch(&mut w, "disabled", NodeState::Unreachable, None, MIDNIGHT);
        assert!(!root.exists());
        set(true);
        arch(&mut w, "disabled", NodeState::On, Some(&hw(MIDNIGHT, "kernel-host")), MIDNIGHT);
        set(false);
        arch(&mut w, "disabled", NodeState::On, Some(&hw(MIDNIGHT + 30_000, "kernel-host")), MIDNIGHT + 30_000);
        arch(&mut w, "disabled", NodeState::Off, None, MIDNIGHT + 31_000);
        arch(&mut w, "disabled", NodeState::On, Some(&hw(MIDNIGHT + 86_400_000, "kernel-host")), MIDNIGHT + 86_400_000);
        let dir = root.join("disabled");
        let names: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["2026-11-21.jsonl"]);
        let file = dir.join("2026-11-21.jsonl");
        assert_eq!(parse(&fs::read_to_string(&file).unwrap()).len(), 1);
        set(true);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        arch(&mut w, "disabled", NodeState::Off, None, MIDNIGHT + 40_000);
        assert_eq!(parse(&fs::read_to_string(&file).unwrap()).len(), 1, "a file with other modes is not written");
    }
}

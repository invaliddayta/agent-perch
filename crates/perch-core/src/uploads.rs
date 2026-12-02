//! Chat uploads in `files/` and `media/` are archived rather than deleted: old ones are packed
//! into monthly archives under `archive/` and can always be found and restored.
//!
//! - Once every file of a month (by mtime, UTC) is at least `PERCH_UPLOAD_ARCHIVE_DAYS` (default
//!   30) days old, that month's files go into `archive/uploads-YYYY-MM.tar.gz` (a plain ustar in
//!   gzip: `tar -xzf` restores it by hand). Files still pending then wait and go into a later part
//!   (`uploads-YYYY-MM.2.tar.gz`, …).
//! - Each archive is read back and every member checked (size + SHA-256) against the original
//!   before anything happens to the originals; then the index `archive/uploads-index.jsonl` gets
//!   one line per file (name, archive, size, mtime, sha256), and only then are the originals removed.
//! - A chat link to an archived file still works: perch-web restores it into place on first use
//!   (`restore`), and the chat does not mark it expired.
//!
//! "Pending" means named by an unlanded message (every agent's `inbox/` and `picked/`), an open
//! question, a pending review or a pending approval (`extra_pending`, from perch-web). Names are
//! matched by their upload id (`f…` / `i…` from `gen_id`) anywhere in those texts, so a path,
//! URL or bare name all count. Files whose names don't look like uploads are never touched.
//! The same pass runs on nodes for their copies (`perch remote sync`, at most hourly).

use crate::fs_util::{append_jsonl, now_ms, utc_fmt};
use crate::paths::Paths;
use crate::reviews::pending_reviews;
use crate::store::{is_valid_file_name, is_valid_media_name, open_questions};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const DAY_MS: u64 = 86_400_000;
const INDEX: &str = "uploads-index.jsonl";

pub fn archive_days() -> u64 {
    std::env::var("PERCH_UPLOAD_ARCHIVE_DAYS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(30)
}

/// One archived file, as in the index.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Archived {
    /// `files/<name>` or `media/<name>`.
    pub name: String,
    /// The archive's file name in `archive/`.
    pub archive: String,
    pub size: u64,
    pub mtime: u64,
    pub sha256: String,
    /// When it was archived (ms).
    pub at: u64,
}

impl std::fmt::Display for Archived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "uploads: archived {} ({} B) into {}", self.name, self.size, self.archive)
    }
}

struct Entry {
    path: PathBuf,
    name: String,
    id: Vec<u8>,
    mtime: u64,
}

fn entries(dir: &Path, kind: &str, valid: fn(&str) -> bool, sep: char) -> Vec<Entry> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let meta = e.path().symlink_metadata().ok()?;
            if !meta.is_file() || !valid(&name) {
                return None;
            }
            let id = name.split(sep).next()?.as_bytes().to_vec();
            let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
            Some(Entry { path: e.path(), name: format!("{kind}/{name}"), id, mtime })
        })
        .collect()
}

/// Upload ids that occur anywhere in the texts fed to it (exact substring match).
struct Finder<'a> {
    ids: &'a HashSet<Vec<u8>>,
    lens: Vec<usize>,
    found: HashSet<Vec<u8>>,
}

impl<'a> Finder<'a> {
    fn new(ids: &'a HashSet<Vec<u8>>) -> Self {
        let mut lens: Vec<usize> = ids.iter().map(Vec::len).collect();
        lens.sort_unstable();
        lens.dedup();
        Finder { ids, lens, found: HashSet::new() }
    }

    fn scan(&mut self, text: &[u8]) {
        for (i, &b) in text.iter().enumerate() {
            if b != b'f' && b != b'i' {
                continue;
            }
            for &l in &self.lens {
                if let Some(s) = text.get(i..i + l)
                    && self.ids.contains(s)
                {
                    self.found.insert(s.to_vec());
                }
            }
        }
    }

    fn scan_file(&mut self, path: &Path) {
        if let Ok(f) = fs::File::open(path) {
            let mut r = BufReader::new(f);
            let mut line = Vec::new();
            while matches!(r.read_until(b'\n', &mut line), Ok(n) if n > 0) {
                self.scan(&line);
                line.clear();
            }
        }
    }

    fn scan_dir(&mut self, dir: &Path) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_file())) {
                self.scan_file(&e.path());
            }
        }
    }
}

/// The first ms of the month after the one `ms` falls in (UTC).
fn next_month_start(ms: u64) -> u64 {
    use chrono::{Datelike, NaiveDate};
    let d = chrono::DateTime::from_timestamp_millis(ms as i64).unwrap_or_default().date_naive();
    let (y, m) = if d.month() == 12 { (d.year() + 1, 1) } else { (d.year(), d.month() + 1) };
    let first = NaiveDate::from_ymd_opt(y, m, 1).and_then(|x| x.and_hms_opt(0, 0, 0));
    first.map(|t| t.and_utc().timestamp_millis() as u64).unwrap_or(u64::MAX)
}

fn mtime_of(m: &fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Copy `r` to `w` (if any), returning the SHA-256 (hex) and byte count.
fn copy_hashed(r: &mut dyn Read, mut w: Option<&mut dyn Write>) -> io::Result<(String, u64)> {
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut n = 0u64;
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            return Ok((hex(&hash.finalize()), n));
        }
        hash.update(&buf[..k]);
        if let Some(w) = w.as_mut() {
            w.write_all(&buf[..k])?;
        }
        n += k as u64;
    }
}

// ---- ustar in gzip, written and read here (no new dependency) ----

fn octal(field: &mut [u8], v: u64) {
    let s = format!("{:0w$o}\0", v, w = field.len() - 1);
    field.copy_from_slice(s.as_bytes());
}

fn header(name: &[u8], size: u64, mtime_s: u64, kind: u8) -> [u8; 512] {
    let mut h = [0u8; 512];
    let n = name.len().min(100);
    h[..n].copy_from_slice(&name[..n]);
    octal(&mut h[100..108], 0o600);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], mtime_s);
    h[148..156].copy_from_slice(b"        ");
    h[156] = kind;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

fn pad(w: &mut impl Write, len: u64) -> io::Result<()> {
    w.write_all(&vec![0u8; ((512 - len % 512) % 512) as usize])
}

/// Append one file to a tar stream; returns its SHA-256 (hex) and size.
fn tar_file(w: &mut impl Write, name: &str, src: &Path, mtime_ms: u64) -> io::Result<(String, u64)> {
    let size = fs::metadata(src)?.len();
    let n = name.as_bytes();
    if n.len() > 99 || !name.is_ascii() {
        // PAX extended header "<len> path=<name>\n", where <len> counts its own digits.
        let base = " path=\n".len() + n.len();
        let mut len = base + 1;
        while len != base + len.to_string().len() {
            len = base + len.to_string().len();
        }
        let rec = format!("{len} path={name}\n");
        w.write_all(&header(b"././@PaxHeader", rec.len() as u64, mtime_ms / 1000, b'x'))?;
        w.write_all(rec.as_bytes())?;
        pad(w, rec.len() as u64)?;
    }
    let short = if n.is_ascii() && n.len() <= 99 { n } else { b"././@LongName".as_slice() };
    w.write_all(&header(short, size, mtime_ms / 1000, b'0'))?;
    let mut f = fs::File::open(src)?.take(size);
    let got = copy_hashed(&mut f, Some(w))?;
    if got.1 != size {
        return Err(io::Error::other(format!("{name} changed while archiving")));
    }
    pad(w, size)?;
    Ok(got)
}

fn parse_octal(f: &[u8]) -> u64 {
    let s = String::from_utf8_lossy(f);
    u64::from_str_radix(s.trim_matches(|c: char| c == '\0' || c == ' '), 8).unwrap_or(0)
}

/// Walk a .tar.gz: `each(name, data)` for every regular file, until it returns false.
fn walk_tgz(path: &Path, mut each: impl FnMut(&str, &mut dyn Read) -> io::Result<bool>) -> io::Result<()> {
    let mut r = BufReader::new(GzDecoder::new(fs::File::open(path)?));
    let mut long: Option<String> = None;
    loop {
        let mut h = [0u8; 512];
        r.read_exact(&mut h)?;
        if h.iter().all(|&b| b == 0) {
            return Ok(());
        }
        let size = parse_octal(&h[124..136]);
        let padded = size.div_ceil(512) * 512;
        match h[156] {
            b'x' => {
                let mut rec = vec![0u8; padded as usize];
                r.read_exact(&mut rec)?;
                let rec = String::from_utf8_lossy(&rec[..size as usize]).into_owned();
                long = rec.lines().find_map(|l| l.split_once(" path=").map(|(_, p)| p.to_string()));
            }
            b'0' | 0 => {
                let end = h[..100].iter().position(|&b| b == 0).unwrap_or(100);
                let name = long.take().unwrap_or_else(|| String::from_utf8_lossy(&h[..end]).into_owned());
                let mut data = (&mut r).take(size);
                let more = each(&name, &mut data)?;
                io::copy(&mut data, &mut io::sink())?;
                io::copy(&mut (&mut r).take(padded - size), &mut io::sink())?;
                if !more {
                    return Ok(());
                }
            }
            _ => {
                io::copy(&mut (&mut r).take(padded), &mut io::sink())?;
            }
        }
    }
}

/// Write `files` (name, path, mtime) to the new archive `dest`, read it back and check every
/// member against its original; `dest` only appears when all of them match.
fn write_verified(dest: &Path, files: &[(&str, &Path, u64)]) -> Result<Vec<(String, u64)>, String> {
    let tmp = dest.with_extension("tmp");
    let fail = |e: String| {
        let _ = fs::remove_file(&tmp);
        Err(e)
    };
    let mut sums = Vec::new();
    let made = (|| -> io::Result<()> {
        let f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        let mut gz = GzEncoder::new(io::BufWriter::new(f), flate2::Compression::default());
        for (name, src, mtime) in files {
            sums.push(tar_file(&mut gz, name, src, *mtime)?);
        }
        gz.write_all(&[0u8; 1024])?;
        let f = gz.finish()?.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()
    })();
    if let Err(e) = made {
        return fail(format!("writing {}: {e}", tmp.display()));
    }
    let want: HashMap<&str, &(String, u64)> = files.iter().map(|(n, _, _)| *n).zip(sums.iter()).collect();
    let mut seen = HashSet::new();
    let check = walk_tgz(&tmp, |name, data| {
        let got = copy_hashed(data, None)?;
        if want.get(name).is_none_or(|w| **w != got) || !seen.insert(name.to_string()) {
            return Err(io::Error::other(format!("{name} does not match its original")));
        }
        Ok(true)
    });
    if let Err(e) = check {
        return fail(format!("verifying {}: {e}", tmp.display()));
    }
    if seen.len() != files.len() {
        return fail(format!("verifying {}: {} of {} files in it", tmp.display(), seen.len(), files.len()));
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        return fail(format!("{}: {e}", dest.display()));
    }
    Ok(sums)
}

/// Archive what is due at `now`. Returns what it archived (each in the index) and the errors.
pub fn archive_uploads(paths: &Paths, now: u64, days: u64, extra_pending: &[String]) -> (Vec<Archived>, Vec<String>) {
    let mut all = entries(&paths.files_dir(), "files", is_valid_file_name, '-');
    all.extend(entries(&paths.media_dir(), "media", is_valid_media_name, '.'));
    // Only months whose newest possible file is old enough.
    all.retain(|e| next_month_start(e.mtime).saturating_add(days * DAY_MS) <= now);
    if all.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let ids: HashSet<Vec<u8>> = all.iter().map(|e| e.id.clone()).collect();
    let mut pending = Finder::new(&ids);
    // Every agent directory, not just `list_agents` (which wants a status file).
    for a in fs::read_dir(paths.agents()).into_iter().flatten().flatten() {
        pending.scan_dir(&a.path().join("inbox"));
        pending.scan_dir(&a.path().join("picked"));
    }
    for q in open_questions(paths) {
        pending.scan(&serde_json::to_vec(&q).unwrap_or_default());
    }
    for r in pending_reviews(paths) {
        pending.scan(&serde_json::to_vec(&r).unwrap_or_default());
    }
    for t in extra_pending {
        pending.scan(t.as_bytes());
    }
    all.retain(|e| !pending.found.contains(&e.id));

    let mut months: BTreeMap<String, Vec<&Entry>> = BTreeMap::new();
    for e in &all {
        months.entry(utc_fmt(e.mtime, "%Y-%m")).or_default().push(e);
    }
    let dir = paths.upload_archive();
    let (mut out, mut errs) = (Vec::new(), Vec::new());
    if months.is_empty() {
        return (out, errs);
    }
    if let Err(e) = fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
        return (out, vec![format!("uploads: {}: {e}", dir.display())]);
    }
    for (month, mut list) in months {
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let name = (1..)
            .map(|n| if n == 1 { format!("uploads-{month}.tar.gz") } else { format!("uploads-{month}.{n}.tar.gz") })
            .find(|n| !dir.join(n).exists())
            .unwrap_or_default();
        let files: Vec<(&str, &Path, u64)> = list.iter().map(|e| (e.name.as_str(), e.path.as_path(), e.mtime)).collect();
        let sums = match write_verified(&dir.join(&name), &files) {
            Ok(s) => s,
            Err(e) => {
                errs.push(format!("uploads: {e}"));
                continue;
            }
        };
        let at = now_ms();
        for (e, (sha256, size)) in list.iter().zip(sums) {
            let rec = Archived { name: e.name.clone(), archive: name.clone(), size, mtime: e.mtime, sha256, at };
            if let Err(err) = append_jsonl(&dir.join(INDEX), &rec) {
                errs.push(format!("uploads: index: {err}; {} kept", e.name));
                continue;
            }
            // Only the exact file that went into the archive is removed.
            let same = fs::symlink_metadata(&e.path).is_ok_and(|m| m.len() == size && mtime_of(&m) == e.mtime);
            if same && fs::remove_file(&e.path).is_ok() {
                out.push(rec);
            }
        }
    }
    (out, errs)
}

/// `archive_uploads` now, at most once an hour per perch home (a stamp in `archive/`).
pub fn archive_now(paths: &Paths, extra_pending: &[String]) -> Vec<String> {
    let stamp = paths.upload_archive().join(".last-pass");
    let now = now_ms();
    let last = fs::metadata(&stamp).map(|m| mtime_of(&m)).unwrap_or(0);
    if now.saturating_sub(last) < 3_600_000 {
        return Vec::new();
    }
    let (done, errs) = archive_uploads(paths, now, archive_days(), extra_pending);
    if paths.upload_archive().is_dir() {
        let _ = fs::write(&stamp, b"");
    }
    done.iter().map(ToString::to_string).chain(errs).collect()
}

fn index_entries(paths: &Paths) -> Vec<Archived> {
    let text = fs::read_to_string(paths.upload_archive().join(INDEX)).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str::<Archived>(l).ok()).collect()
}

/// Whether `name` (`files/…` or `media/…`) is in the index (cached by the index's mtime and size).
pub fn is_archived(paths: &Paths, name: &str) -> bool {
    type Cache = Option<(PathBuf, u64, HashSet<String>)>;
    static CACHE: Mutex<Cache> = Mutex::new(None);
    let index = paths.upload_archive().join(INDEX);
    let Ok(meta) = fs::metadata(&index) else { return false };
    let key = mtime_of(&meta) ^ meta.len();
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if c.as_ref().is_none_or(|(p, k, _)| *p != index || *k != key) {
        *c = Some((index, key, index_entries(paths).into_iter().map(|a| a.name).collect()));
    }
    c.as_ref().is_some_and(|(_, _, n)| n.contains(name))
}

/// Put an archived upload back in place, checked against its SHA-256. Ok(path) also when it is
/// there already.
pub fn restore(paths: &Paths, name: &str) -> Result<PathBuf, String> {
    let dest = match name.split_once('/') {
        Some(("files", f)) if is_valid_file_name(f) => paths.file(f),
        Some(("media", f)) if is_valid_media_name(f) => paths.media(f),
        _ => return Err(format!("{name}: not an upload name (files/… or media/…)")),
    };
    if dest.exists() {
        return Ok(dest);
    }
    let rec = index_entries(paths).into_iter().rfind(|a| a.name == name).ok_or_else(|| format!("{name} is not in the upload archive"))?;
    let src = paths.upload_archive().join(&rec.archive);
    let dir = dest.parent().map(Path::to_path_buf).unwrap_or_default();
    let tmp = dir.join(format!(".restore-{}-{}", std::process::id(), now_ms()));
    let mut ok = false;
    let walked = walk_tgz(&src, |member, data| {
        if member != name {
            return Ok(true);
        }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        let (sha, _) = copy_hashed(data, Some(&mut f))?;
        f.sync_all()?;
        ok = sha == rec.sha256;
        Ok(false)
    });
    if let Err(e) = walked {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", src.display()));
    }
    if !ok {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{name}: not found intact in {}", rec.archive));
    }
    fs::rename(&tmp, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    // 2030-03-15 (UTC): February's files are due on 31 March, so not yet; January's are.
    const NOW: u64 = 1_899_806_400_000;

    fn setup() -> (tempfile::TempDir, Paths) {
        let t = tempfile::tempdir().unwrap();
        let p = Paths::new(t.path().join("perch"));
        fs::create_dir_all(p.files_dir()).unwrap();
        fs::create_dir_all(p.media_dir()).unwrap();
        (t, p)
    }

    /// Writes `size` bytes (a pattern) at `rel` with an mtime `days` before NOW.
    fn put(p: &Paths, rel: &str, size: usize, days: f64) -> PathBuf {
        let path = p.root.join(rel);
        fs::write(&path, (0..size).map(|i| (i * 7 % 251) as u8).collect::<Vec<_>>()).unwrap();
        let t = SystemTime::UNIX_EPOCH + Duration::from_millis(NOW - (days * DAY_MS as f64) as u64);
        fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();
        path
    }

    fn names(v: &[Archived]) -> Vec<&str> {
        v.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn whole_months_past_the_limit_are_archived_verified_indexed_and_restorable() {
        let (_t, p) = setup();
        assert_eq!(utc_fmt(NOW, "%Y-%m-%d"), "2030-03-15");
        let long = format!("files/fmabc12345601-{}.pdf", "Überlänge_".repeat(10));
        let jan = [
            put(&p, "media/imabc12345600.png", 70_000, 60.0),
            put(&p, &long, 1000, 50.0),
            put(&p, "files/fmabc12345602-notes.md", 0, 45.0),
        ];
        let feb = put(&p, "media/imabc12345603.png", 10, 40.0); // February: not due before 31 March
        let unknown = put(&p, "files/notes.txt", 10, 400.0);
        let pending = put(&p, "files/fmabc12345604-p.bin", 10, 50.0);
        let d = p.inbox("w");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("m.json"), r#"{"text":"read fmabc12345604-p.bin"}"#).unwrap();

        let (done, errs) = archive_uploads(&p, NOW, 30, &[]);
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(names(&done), [long.as_str(), "files/fmabc12345602-notes.md", "media/imabc12345600.png"]);
        assert!(done.iter().all(|a| a.archive == "uploads-2030-01.tar.gz"));
        assert!(jan.iter().all(|f| !f.exists()), "originals go only after the check");
        assert!(feb.exists() && unknown.exists() && pending.exists());
        assert!(is_archived(&p, "media/imabc12345600.png") && !is_archived(&p, "media/imabc12345603.png"));
        assert_eq!(fs::metadata(p.upload_archive()).unwrap().permissions().mode() & 0o777, 0o700);

        // Standard tools read it (when there is a tar here).
        if let Ok(o) = std::process::Command::new("tar").arg("-tzf").arg(p.upload_archive().join("uploads-2030-01.tar.gz")).output() {
            let list = String::from_utf8_lossy(&o.stdout);
            assert!(o.status.success() && list.contains(&long) && list.contains("media/imabc12345600.png"), "{list}");
        }

        // Restore puts back the same bytes; a second call is a no-op.
        let back = restore(&p, &long).unwrap();
        assert_eq!(fs::read(&back).unwrap(), (0..1000).map(|i| (i * 7 % 251) as u8).collect::<Vec<_>>());
        assert_eq!(restore(&p, &long).unwrap(), back);
        assert!(restore(&p, "media/imabc12345699.png").is_err(), "never archived");
        assert!(restore(&p, "files/../x").is_err());

        // Once the message landed, the pending file goes into a second part of January.
        fs::remove_file(d.join("m.json")).unwrap();
        let (more, _) = archive_uploads(&p, NOW, 30, &[]);
        let parts: Vec<&str> = more.iter().map(|a| a.archive.as_str()).collect();
        assert!(parts.contains(&"uploads-2030-01.2.tar.gz"), "{parts:?}");
        assert!(!pending.exists());
    }

    #[test]
    fn a_bad_archive_keeps_the_originals() {
        let (_t, p) = setup();
        let f = put(&p, "media/imabc12345610.png", 100, 60.0);
        fs::create_dir_all(p.upload_archive()).unwrap();
        // The target's temp name is taken by a directory: writing fails, nothing is removed.
        fs::create_dir_all(p.upload_archive().join("uploads-2030-01.tar.tmp")).unwrap();
        let (done, errs) = archive_uploads(&p, NOW, 30, &[]);
        assert!(done.is_empty() && errs.len() == 1 && f.exists(), "{errs:?}");
        assert!(!p.upload_archive().join("uploads-2030-01.tar.gz").exists());
        assert!(!is_archived(&p, "media/imabc12345610.png"));
    }

    #[test]
    fn month_boundaries() {
        assert_eq!(utc_fmt(next_month_start(NOW), "%Y-%m-%d %H:%M"), "2030-04-01 00:00");
        let dec = chrono::NaiveDate::from_ymd_opt(2029, 12, 31).unwrap().and_hms_opt(23, 0, 0).unwrap();
        assert_eq!(utc_fmt(next_month_start(dec.and_utc().timestamp_millis() as u64), "%Y-%m-%d"), "2030-01-01");
    }
}

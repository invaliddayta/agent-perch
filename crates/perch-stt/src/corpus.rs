//! Local dictation corpus inspection & export helpers.
//!
//! Provides `list`, `export`, `manifest` (`--candidates`), and `play` helpers operating strictly
//! inside the private corpus directory with `0600` + `O_EXCL` + `O_NOFOLLOW`.

use crate::store::is_valid_take_id;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusRow {
    pub id: String,
    pub audio: String,
    pub audio_ms: u64,
    pub started_at: u64,
    pub client: String,
    pub status: String,
    pub raw_text: Option<String>,
    pub last_partial: String,
    pub sent: bool,
    pub sent_text: Option<String>,
    pub sends: Vec<Value>,
}

fn is_valid_output_name(name: &str, suffix: &str) -> bool {
    perch_core::re!(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,99}$")
        .is_match(name)
        && name.ends_with(suffix)
}

fn open_private_output(root: &Path, name: &str, suffix: &str) -> Result<(PathBuf, File), String> {
    if !is_valid_output_name(name, suffix) {
        return Err(format!(
            "Use a simple basename ending in {suffix}. Output stays in {}.",
            root.display()
        ));
    }
    let path = root.join(name);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    Ok((path, file))
}

/// Unix ms as `YYYY-MM-DDTHH:MM:SS+00:00` (Python's `datetime.isoformat`).
pub fn format_utc_iso_seconds(epoch_ms: u64) -> String {
    perch_core::fs_util::utc_fmt(epoch_ms, "%Y-%m-%dT%H:%M:%S+00:00")
}

/// Read and join `index.jsonl` takes and sends in insertion order, matching `scripts/dictation-corpus.py`.
pub fn read_corpus_rows(root: &Path) -> io::Result<Vec<CorpusRow>> {
    let index = root.join("index.jsonl");
    if !index.exists() {
        return Ok(Vec::new());
    }
    let f = File::open(&index)?;
    let reader = BufReader::new(f);

    let mut take_order: Vec<String> = Vec::new();
    let mut takes: HashMap<String, Value> = HashMap::new();
    let mut links: HashMap<String, Vec<Value>> = HashMap::new();

    for line in reader.lines() {
        let line = line?;
        let Ok(r) = serde_json::from_str::<Value>(&line) else {
            continue; // incomplete write (e.g. dashboard stopped)
        };
        match r.get("type").and_then(|v| v.as_str()) {
            Some("take") => {
                if let Some(id) = r.get("id").and_then(|v| v.as_str()) {
                    if !takes.contains_key(id) {
                        take_order.push(id.to_string());
                    }
                    takes.insert(id.to_string(), r);
                }
            }
            Some("send") => {
                if let Some(ids) = r.get("takeIds").and_then(|v| v.as_array()) {
                    for tid in ids.iter().filter_map(|v| v.as_str()) {
                        links.entry(tid.to_string()).or_default().push(r.clone());
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for take_id in take_order {
        if !is_valid_take_id(&take_id) {
            continue;
        }
        let Some(take) = takes.get(&take_id) else {
            continue;
        };
        let audio = root.join(format!("{take_id}.wav"));
        let Ok(meta) = fs::symlink_metadata(&audio) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let sends = links.remove(&take_id).unwrap_or_default();
        let sent_text = if sends.len() == 1 {
            sends[0]
                .get("sentText")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        } else {
            None
        };
        out.push(CorpusRow {
            id: take_id,
            audio: audio.to_string_lossy().into_owned(),
            audio_ms: take.get("audioMs").and_then(|v| v.as_u64()).unwrap_or(0),
            started_at: take.get("startedAt").and_then(|v| v.as_u64()).unwrap_or(0),
            client: take
                .get("client")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
            status: take
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("error")
                .to_string(),
            raw_text: take
                .get("rawText")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            last_partial: take
                .get("lastPartial")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            sent: !sends.is_empty(),
            sent_text,
            sends,
        });
    }
    Ok(out)
}

pub fn format_list_line(r: &CorpusRow) -> String {
    let date = format_utc_iso_seconds(r.started_at);
    let secs = r.audio_ms as f64 / 1000.0;
    let sent = if r.sent { "sent" } else { "unsent" };
    format!(
        "{} {} {} {} {:.2}s {}",
        r.id, date, r.client, r.status, secs, sent
    )
}

/// `dictation list`: metadata lines without transcript text.
pub fn list_corpus(root: &Path) -> io::Result<Vec<String>> {
    Ok(read_corpus_rows(root)?
        .iter()
        .map(format_list_line)
        .collect())
}

/// `dictation export <id> <name.wav>`: copy a take's WAV under a fresh `0600` filename inside `root`.
pub fn export_take(root: &Path, id: &str, name: &str) -> Result<PathBuf, String> {
    let rows = read_corpus_rows(root).map_err(|e| e.to_string())?;
    let matched = rows
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| "No take with that ID.".to_string())?;
    let (dest_path, mut out) = open_private_output(root, name, ".wav")?;
    let mut src = File::open(&matched.audio)
        .map_err(|e| format!("failed to open {}: {e}", matched.audio))?;
    io::copy(&mut src, &mut out).map_err(|e| format!("copy failed: {e}"))?;
    Ok(dest_path)
}

/// Returns true if a corpus row qualifies under `--candidates`:
/// complete (`status == "final"`), non-empty `rawText`, non-empty `sentText` (implies single send),
/// and that single send references exactly 1 take ID.
pub fn is_candidate(r: &CorpusRow) -> bool {
    if r.status != "final" {
        return false;
    }
    if !r.raw_text.as_deref().is_some_and(|s| !s.is_empty()) {
        return false;
    }
    if !r.sent_text.as_deref().is_some_and(|s| !s.is_empty()) {
        return false;
    }
    r.sends
        .first()
        .and_then(|s| s.get("takeIds"))
        .and_then(|t| t.as_array())
        .map(|a| a.len())
        == Some(1)
}

/// `dictation manifest <name.jsonl> [--candidates]`: write a private JSONL manifest inside `root`.
pub fn write_manifest(
    root: &Path,
    name: &str,
    candidates_only: bool,
) -> Result<(usize, PathBuf), String> {
    if !root.is_dir() {
        return Err(format!("No corpus directory yet: {}", root.display()));
    }
    let rows = read_corpus_rows(root).map_err(|e| e.to_string())?;
    let (dest_path, mut out) = open_private_output(root, name, ".jsonl")?;
    let mut count = 0usize;
    for r in rows {
        if candidates_only && !is_candidate(&r) {
            continue;
        }
        let line = serde_json::to_string(&r).map_err(|e| e.to_string())?;
        out.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        out.write_all(b"\n").map_err(|e| e.to_string())?;
        count += 1;
    }
    Ok((count, dest_path))
}

/// `dictation play <id>`: invoke local `ffplay` on the matching take WAV.
pub fn play_take(root: &Path, id: &str) -> Result<(), String> {
    let rows = read_corpus_rows(root).map_err(|e| e.to_string())?;
    let matched = rows
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| "No take with that ID.".to_string())?;
    let status = Command::new("ffplay")
        .args(["-nodisp", "-autoexit", "-loglevel", "error", &matched.audio])
        .status()
        .map_err(|e| format!("failed to run ffplay: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("ffplay exited with status {status}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Destination, DictationStore, SttClient, Take, TakeStatus};
    use perch_core::paths::Paths;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn mk_take(status: TakeStatus, raw_text: Option<&str>, started_at: u64) -> Take {
        Take {
            id: perch_core::fs_util::uuid_v4(),
            started_at,
            ended_at: started_at + 1000,
            rate: 16_000,
            client: SttClient::Web,
            status,
            raw_text: raw_text.map(str::to_string),
            decode_ms: Some(42),
            last_partial: "part".to_string(),
        }
    }

    #[test]
    fn utc_iso_formatting_matches_python() {
        assert_eq!(format_utc_iso_seconds(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(
            format_utc_iso_seconds(1_700_000_000_000),
            "2023-11-14T22:13:20+00:00"
        );
        assert_eq!(
            format_utc_iso_seconds(1_709_164_800_000),
            "2024-02-29T00:00:00+00:00"
        );
    }

    #[test]
    fn corpus_list_export_and_manifest_candidates() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("settings.json"), r#"{"stt":{"keepAudio":true}}"#).unwrap();
        let store = DictationStore::new(Paths::new(tmp.path()));
        let root = store.corpus_dir();
        let pcm_1s = vec![0u8; 32_000]; // 1.00s at 16 kHz

        // 1. Clean candidate: final + non-empty rawText + single-take single-send
        let t_cand = mk_take(TakeStatus::Final, Some("hello world"), 1_700_000_000_000);
        // 2 & 3. Multi-take send (not a candidate)
        let t_m1 = mk_take(TakeStatus::Final, Some("part one"), 1_700_000_005_000);
        let t_m2 = mk_take(TakeStatus::Final, Some("part two"), 1_700_000_010_000);
        // 4. Interrupted take (not a candidate)
        let t_int = mk_take(TakeStatus::Interrupted, None, 1_700_000_015_000);
        // 5. Unsent final take (not a candidate)
        let t_unsent = mk_take(TakeStatus::Final, Some("never sent"), 1_700_000_020_000);

        store.store_take(t_cand.clone(), pcm_1s.clone()).wait();
        store.store_take(t_m1.clone(), pcm_1s.clone()).wait();
        store.store_take(t_m2.clone(), pcm_1s.clone()).wait();
        store.store_take(t_int.clone(), pcm_1s.clone()).wait();
        store.store_take(t_unsent.clone(), pcm_1s.clone()).wait();

        store
            .link_dictation(
                std::slice::from_ref(&t_cand.id),
                "Hello world.",
                Destination::Chat,
            )
            .wait();
        store
            .link_dictation(
                &[t_m1.id.clone(), t_m2.id.clone()],
                "part one part two",
                Destination::Chat,
            )
            .wait();

        // list omits transcript text and prints exact metadata format
        let lines = list_corpus(&root).unwrap();
        assert_eq!(lines.len(), 5);
        assert_eq!(
            lines[0],
            format!("{} 2023-11-14T22:13:20+00:00 web final 1.00s sent", t_cand.id)
        );
        assert!(lines[4].ends_with(" 1.00s unsent"));
        for line in &lines {
            assert!(!line.contains("hello world"));
            assert!(!line.contains("never sent"));
        }

        // export validates basename and writes 0600 byte-exact copy inside root
        assert!(export_take(&root, &t_cand.id, "../escape.wav").is_err());
        assert!(export_take(&root, &t_cand.id, "bad.txt").is_err());
        let exported = export_take(&root, &t_cand.id, "review.wav").unwrap();
        assert_eq!(exported, root.join("review.wav"));
        assert_eq!(fs::metadata(&exported).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::read(&exported).unwrap(),
            fs::read(root.join(format!("{}.wav", t_cand.id))).unwrap()
        );
        // Existing export name refused (O_EXCL)
        assert!(export_take(&root, &t_cand.id, "review.wav").is_err());

        // manifest all vs --candidates
        let (all_n, all_path) = write_manifest(&root, "all.jsonl", false).unwrap();
        assert_eq!(all_n, 5);
        assert_eq!(fs::metadata(&all_path).unwrap().permissions().mode() & 0o777, 0o600);

        let (cand_n, cand_path) = write_manifest(&root, "candidates.jsonl", true).unwrap();
        assert_eq!(cand_n, 1);
        let cand_line = fs::read_to_string(&cand_path).unwrap();
        let cand_row: CorpusRow = serde_json::from_str(cand_line.trim()).unwrap();
        assert_eq!(cand_row.id, t_cand.id);
        assert_eq!(cand_row.sent_text.as_deref(), Some("Hello world."));
        assert_eq!(cand_row.raw_text.as_deref(), Some("hello world"));
    }
}

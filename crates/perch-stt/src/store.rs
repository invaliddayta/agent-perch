//! Private, local dictation corpus writer (`DictationStore`).
//!
//! - Off by default; opt in via `{"stt": {"keepAudio": true}}` in `~/.perch/settings.json`
//!   (checked live without restart; fails closed on unreadable/malformed settings).
//! - Corpus root: `$PERCH_STT_CORPUS_DIR`, or `~/data/voice/perch-dictation` for default
//!   `~/.perch`, else `$PERCH_HOME/perch-dictation`.
//! - Strict private permissions: dir `0700`, files `0600`, UID check, `O_NOFOLLOW`, `O_CREAT|O_EXCL` WAVs.
//! - Bounded serialized background queue (max 256 items, max 128 MiB PCM backlog); never throws to callers
//!   and never logs transcripts, filenames, or user-supplied error messages.

use perch_core::fs_util::now_ms;
use perch_core::paths::Paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

pub const MAX_PENDING_ITEMS: usize = 256;
pub const MAX_PENDING_PCM_BYTES: usize = 128 * 1024 * 1024;

const README_CONTENT: &str = "\
# Private perch dictation

Local speech-to-text corpus. Takes may contain background conversations or sensitive
information. Keep this directory private and do not upload, commit, or sync it without
reviewing consent and content first. There is no automatic retention limit.

Each WAV contains the original mono s16le sample stream at the stated sample rate.
Join the take and send events in index.jsonl by take id. No send event means unsent.
The send text is the submitted composer text, not necessarily a verbatim transcript.
Use `perch dictation list|export|manifest|play` to inspect local takes.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SttClient {
    Android,
    Web,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TakeStatus {
    Final,
    Interrupted,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Take {
    pub id: String,
    pub started_at: u64,
    pub ended_at: u64,
    pub rate: u32,
    pub client: SttClient,
    pub status: TakeStatus,
    pub raw_text: Option<String>,
    pub decode_ms: Option<u64>,
    pub last_partial: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Destination {
    Chat,
    Worker {
        worker: String,
    },
    Answer {
        #[serde(rename = "questionId")]
        question_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        worker: Option<String>,
    },
    Review {
        #[serde(rename = "reviewId")]
        review_id: String,
        #[serde(rename = "fileIndex")]
        file_index: usize,
        source: String,
    },
}

pub fn is_valid_take_id(id: &str) -> bool {
    perch_core::re!(r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
    .is_match(id)
}

/// Resolve the dictation corpus directory for a given `Paths`.
/// Honors `PERCH_STT_CORPUS_DIR`; otherwise default `~/.perch` maps to
/// `~/data/voice/perch-dictation` and alternate/test homes map to `<root>/perch-dictation`.
pub fn dictation_dir_for(paths: &Paths) -> PathBuf {
    perch_core::paths::dictation_dir_for(&paths.root)
}

/// Build a 44-byte mono 16-bit signed LE PCM RIFF/WAVE header.
pub fn wav_header(data_bytes: u32, rate: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36u32.saturating_add(data_bytes)).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate.saturating_mul(2)).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

fn check_dir(root: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_dir()
        || (meta.mode() & 0o777) != 0o700
        || meta.uid() != current_uid()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "corpus permissions",
        ));
    }
    Ok(true)
}

fn ensure_private_corpus_dir(root: &Path) -> io::Result<()> {
    // Only create & set 0700 when `root` does not yet exist; NEVER tighten/overwrite an
    // existing directory's permissions so tampering (e.g. chmod 0755) is rejected by check_dir!
    match fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = root.parent() {
                fs::create_dir_all(parent)?;
            }
            match DirBuilder::new().mode(0o700).create(root) {
                Ok(()) => {
                    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
        Ok(_) => {}
    }

    if !check_dir(root)? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "missing corpus directory",
        ));
    }

    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("README.md"))
    {
        Ok(mut f) => {
            f.write_all(README_CONTENT.as_bytes())?;
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }

    Ok(())
}

fn append_index_row(root: &Path, row: &Value) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("index.jsonl"))?;
    let meta = f.metadata()?;
    if !meta.file_type().is_file()
        || (meta.mode() & 0o777) != 0o600
        || meta.uid() != current_uid()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "index permissions",
        ));
    }
    let mut line =
        serde_json::to_string(row).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    f.write_all(line.as_bytes())?;
    Ok(())
}

fn keep_audio(paths: &Paths) -> io::Result<bool> {
    let text = match fs::read_to_string(paths.settings()) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let val: Value = serde_json::from_str(&text)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid settings"))?;
    let keep = val
        .get("stt")
        .and_then(|s| s.get("keepAudio"))
        .and_then(|b| b.as_bool())
        == Some(true);
    Ok(keep)
}

enum Task {
    StoreTake {
        take: Take,
        pcm: Vec<u8>,
    },
    LinkDictation {
        take_ids: Vec<String>,
        sent_at: u64,
        sent_text: String,
        to: Destination,
    },
}

struct QueueItem {
    task: Task,
    weight_bytes: usize,
    done: Arc<(Mutex<bool>, Condvar)>,
}

struct QueueState {
    items: VecDeque<QueueItem>,
    pending: usize,
    pending_pcm: usize,
    warned: bool,
    closed: bool,
}

/// Handle returned by [`DictationStore::store_take`] and [`DictationStore::link_dictation`].
/// Callers may ignore it (fire-and-forget) or call [`WriteHandle::wait`] to synchronize.
#[derive(Clone)]
pub struct WriteHandle {
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl WriteHandle {
    fn completed() -> Self {
        Self {
            done: Arc::new((Mutex::new(true), Condvar::new())),
        }
    }

    /// Block until this queued operation finishes (or was dropped).
    pub fn wait(&self) {
        let (lock, cv) = &*self.done;
        let mut finished = lock.lock().unwrap();
        while !*finished {
            finished = cv.wait(finished).unwrap();
        }
    }
}

struct StoreInner {
    paths: Paths,
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for StoreInner {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.queue;
            let mut st = lock.lock().unwrap();
            st.closed = true;
            cv.notify_all();
        }
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub struct DictationStore {
    inner: Arc<StoreInner>,
}

impl DictationStore {
    pub fn new(paths: Paths) -> Self {
        let queue = Arc::new((
            Mutex::new(QueueState {
                items: VecDeque::new(),
                pending: 0,
                pending_pcm: 0,
                warned: false,
                closed: false,
            }),
            Condvar::new(),
        ));
        let q_bg = queue.clone();
        let paths_bg = paths.clone();
        let handle = thread::Builder::new()
            .name("perch-stt-store".to_string())
            .spawn(move || {
                worker_loop(paths_bg, q_bg);
            })
            .expect("spawn perch-stt-store thread");

        Self {
            inner: Arc::new(StoreInner {
                paths,
                queue,
                worker: Mutex::new(Some(handle)),
            }),
        }
    }

    pub fn corpus_dir(&self) -> PathBuf {
        dictation_dir_for(&self.inner.paths)
    }

    /// Wait until all currently queued operations have completed.
    pub fn flush(&self) {
        let (lock, cv) = &*self.inner.queue;
        let mut st = lock.lock().unwrap();
        while st.pending > 0 {
            st = cv.wait(st).unwrap();
        }
    }

    fn enqueue(&self, task: Task, weight_bytes: usize) -> WriteHandle {
        let (lock, cv) = &*self.inner.queue;
        let mut st = lock.lock().unwrap();
        if st.closed
            || st.pending >= MAX_PENDING_ITEMS
            || st.pending_pcm.saturating_add(weight_bytes) > MAX_PENDING_PCM_BYTES
        {
            if !st.warned {
                eprintln!("stt store: backlog full; capture provenance dropped");
                st.warned = true;
            }
            return WriteHandle::completed();
        }
        st.pending += 1;
        st.pending_pcm += weight_bytes;
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        st.items.push_back(QueueItem {
            task,
            weight_bytes,
            done: done.clone(),
        });
        cv.notify_all();
        WriteHandle { done }
    }

    /// Queue writing a WAV and appending a `type: "take"` row to `index.jsonl`.
    pub fn store_take(&self, take: Take, pcm: Vec<u8>) -> WriteHandle {
        if !is_valid_take_id(&take.id) {
            return WriteHandle::completed();
        }
        let weight = pcm.len();
        self.enqueue(Task::StoreTake { take, pcm }, weight)
    }

    /// Queue appending a `type: "send"` row linking verified take WAVs to submitted text.
    pub fn link_dictation(
        &self,
        ids: &[String],
        sent_text: &str,
        to: Destination,
    ) -> WriteHandle {
        if ids.is_empty() || sent_text.is_empty() {
            return WriteHandle::completed();
        }
        let mut seen = HashSet::new();
        let mut take_ids = Vec::new();
        for id in ids.iter().take(128) {
            if is_valid_take_id(id) && seen.insert(id.clone()) {
                take_ids.push(id.clone());
            }
        }
        if take_ids.is_empty() {
            return WriteHandle::completed();
        }
        let sent_at = now_ms();
        let weight = sent_text.len() * 2;
        self.enqueue(
            Task::LinkDictation {
                take_ids,
                sent_at,
                sent_text: sent_text.to_string(),
                to,
            },
            weight,
        )
    }
}

fn execute_task(paths: &Paths, task: Task) -> io::Result<()> {
    if !keep_audio(paths)? {
        return Ok(());
    }
    let root = dictation_dir_for(paths);
    match task {
        Task::StoreTake { take, pcm } => {
            ensure_private_corpus_dir(&root)?;
            let audio = format!("{}.wav", take.id);
            let wav_path = root.join(&audio);
            let data_len = u32::try_from(pcm.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "wav too large"))?;
            let hdr = wav_header(data_len, take.rate);

            let res: io::Result<()> = (|| {
                {
                    let mut f = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(&wav_path)?;
                    f.write_all(&hdr)?;
                    f.write_all(&pcm)?;
                }
                let audio_ms = if take.rate > 0 {
                    ((pcm.len() as f64 * 500.0) / (take.rate as f64)).round() as u64
                } else {
                    0
                };
                let mut row = serde_json::to_value(&take)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("type".to_string(), json!("take"));
                    obj.insert("audio".to_string(), json!(audio));
                    obj.insert("audioMs".to_string(), json!(audio_ms));
                }
                append_index_row(&root, &row)?;
                Ok(())
            })();

            if let Err(e) = res {
                let _ = fs::remove_file(&wav_path);
                return Err(e);
            }
            Ok(())
        }
        Task::LinkDictation {
            take_ids,
            sent_at,
            sent_text,
            to,
        } => {
            if !check_dir(&root)? {
                return Ok(());
            }
            let uid = current_uid();
            let mut known = Vec::new();
            for id in take_ids {
                let p = root.join(format!("{id}.wav"));
                match fs::symlink_metadata(&p) {
                    Ok(meta) => {
                        if meta.file_type().is_file()
                            && (meta.mode() & 0o777) == 0o600
                            && meta.uid() == uid
                        {
                            known.push(id);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            if !known.is_empty() {
                let row = json!({
                    "type": "send",
                    "sentAt": sent_at,
                    "takeIds": known,
                    "sentText": sent_text,
                    "to": to,
                });
                append_index_row(&root, &row)?;
            }
            Ok(())
        }
    }
}

fn worker_loop(paths: Paths, queue: Arc<(Mutex<QueueState>, Condvar)>) {
    loop {
        let item = {
            let (lock, cv) = &*queue;
            let mut st = lock.lock().unwrap();
            while st.items.is_empty() && !st.closed {
                st = cv.wait(st).unwrap();
            }
            match st.items.pop_front() {
                Some(it) => it,
                None => return, // closed and drained
            }
        };

        if let Err(e) = execute_task(&paths, item.task) {
            // Never log transcripts, filenames, or user-supplied error messages.
            let code = e
                .raw_os_error()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "invalid settings or permissions".to_string());
            eprintln!("stt store: write failed ({code})");
        }

        {
            let (lock, cv) = &*item.done;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }

        {
            let (lock, cv) = &*queue;
            let mut st = lock.lock().unwrap();
            st.pending = st.pending.saturating_sub(1);
            st.pending_pcm = st.pending_pcm.saturating_sub(item.weight_bytes);
            st.warned = false;
            cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn sample_take(rate: u32) -> Take {
        Take {
            id: perch_core::fs_util::uuid_v4(),
            started_at: 1000,
            ended_at: 2000,
            rate,
            client: SttClient::Web,
            status: TakeStatus::Final,
            raw_text: Some("initial text".to_string()),
            decode_ms: Some(65),
            last_partial: "initial".to_string(),
        }
    }

    fn read_index(dir: &Path) -> Vec<Value> {
        fs::read_to_string(dir.join("index.jsonl"))
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().mode() & 0o777
    }

    fn enable_keep_audio(root: &Path) {
        fs::write(root.join("settings.json"), r#"{"stt":{"keepAudio":true}}"#).unwrap();
    }

    #[test]
    fn private_wavs_are_byte_exact_and_describe_actual_sample_rate() {
        let tmp = tempdir().unwrap();
        enable_keep_audio(tmp.path());
        let store = DictationStore::new(Paths::new(tmp.path()));
        let dir = store.corpus_dir();
        let data = vec![0u8, 128, 255, 127, 4, 99];
        let t = sample_take(48_000);
        let audio = format!("{}.wav", t.id);

        store.store_take(t.clone(), data.clone()).wait();

        let wav = fs::read(dir.join(&audio)).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + data.len() as u32);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), t.rate);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), data.len() as u32);
        assert_eq!(&wav[44..], data.as_slice());

        let rows = read_index(&dir);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            json!({
                "type": "take",
                "id": t.id,
                "startedAt": 1000,
                "endedAt": 2000,
                "rate": 48000,
                "client": "web",
                "status": "final",
                "rawText": "initial text",
                "decodeMs": 65,
                "lastPartial": "initial",
                "audio": audio,
                "audioMs": 0
            })
        );

        assert_eq!(mode(&dir), 0o700);
        for file in [&audio, "index.jsonl", "README.md"] {
            assert_eq!(mode(&dir.join(file)), 0o600, "mode mismatch for {file}");
        }
    }

    #[test]
    fn send_joins_multiple_takes_before_disk_writes_finish_and_ignores_unknown_dups() {
        let tmp = tempdir().unwrap();
        enable_keep_audio(tmp.path());
        let store = DictationStore::new(Paths::new(tmp.path()));
        let dir = store.corpus_dir();
        let data = vec![0u8, 128, 255, 127, 4, 99];

        let a = sample_take(16_000);
        let b = sample_take(16_000);
        let unsent = sample_take(16_000);

        let _ = store.store_take(a.clone(), data.clone());
        let _ = store.store_take(b.clone(), data.clone());
        let _ = store.store_take(unsent.clone(), data.clone());

        let to = Destination::Answer {
            question_id: "question-123".to_string(),
            worker: Some("test-worker".to_string()),
        };
        store
            .link_dictation(
                &[
                    a.id.clone(),
                    a.id.clone(),
                    "../../bad".to_string(),
                    perch_core::fs_util::uuid_v4(),
                    b.id.clone(),
                ],
                "edited text",
                to.clone(),
            )
            .wait();
        store
            .link_dictation(&["unknown".to_string()], "typed text", Destination::Chat)
            .wait();

        let rows = read_index(&dir);
        let types: Vec<&str> = rows.iter().map(|r| r["type"].as_str().unwrap()).collect();
        assert_eq!(types, vec!["take", "take", "take", "send"]);
        assert_eq!(rows[3]["takeIds"], json!([a.id, b.id]));
        assert_eq!(rows[3]["sentText"], json!("edited text"));
        assert_eq!(
            rows[3]["to"],
            json!({ "kind": "answer", "questionId": "question-123", "worker": "test-worker" })
        );
        assert!(rows[3]["sentAt"].as_u64().unwrap() > 0);
    }

    #[test]
    fn opt_in_and_opt_out_applied_without_restart_and_malformed_settings_fail_closed() {
        let tmp = tempdir().unwrap();
        let store = DictationStore::new(Paths::new(tmp.path()));
        let dir = store.corpus_dir();
        let data = vec![0u8, 128, 255, 127, 4, 99];

        // Default (missing settings.json or empty {}): nothing is stored.
        let a = sample_take(16_000);
        let b = sample_take(16_000);
        store.store_take(a.clone(), data.clone()).wait();
        assert!(!dir.exists());

        fs::write(tmp.path().join("settings.json"), "{}").unwrap();
        store.store_take(a.clone(), data.clone()).wait();
        assert!(!dir.exists());

        // Opting in takes effect live without restart.
        enable_keep_audio(tmp.path());
        store.store_take(a.clone(), data.clone()).wait();
        assert_eq!(read_index(&dir).len(), 1);

        // Opting back out stops recording immediately without restart.
        fs::write(tmp.path().join("settings.json"), r#"{"stt":{"keepAudio":false}}"#).unwrap();
        store.store_take(b.clone(), data.clone()).wait();
        store
            .link_dictation(std::slice::from_ref(&a.id), "not recorded", Destination::Chat)
            .wait();
        assert_eq!(read_index(&dir).len(), 1);
        assert!(!dir.join(format!("{}.wav", b.id)).exists());

        // Malformed settings.json also fails closed.
        fs::write(tmp.path().join("settings.json"), "{bad json").unwrap();
        store.store_take(b.clone(), data.clone()).wait();
        assert_eq!(read_index(&dir).len(), 1);

        // Re-enabled when explicitly set to true again.
        enable_keep_audio(tmp.path());
        store.store_take(b.clone(), data.clone()).wait();
        assert_eq!(read_index(&dir).len(), 2);
    }

    #[test]
    fn write_failures_do_not_throw_and_private_permissions_and_nofollow_enforced() {
        let tmp = tempdir().unwrap();
        enable_keep_audio(tmp.path());
        let store = DictationStore::new(Paths::new(tmp.path()));
        let dir = store.corpus_dir();
        let data = vec![0u8, 128, 255, 127, 4, 99];

        let a = sample_take(16_000);
        let b = sample_take(16_000);
        store.store_take(a.clone(), data.clone()).wait();

        // Looser directory permissions (0755) must refuse writes without silently chmod'ing
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        store.store_take(b.clone(), data.clone()).wait();
        store
            .link_dictation(std::slice::from_ref(&a.id), "do not write", Destination::Chat)
            .wait();
        assert_eq!(read_index(&dir).len(), 1);

        // Symlink on index.jsonl must be refused by O_NOFOLLOW and roll back the WAV
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(dir.join("index.jsonl")).unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, "don't change").unwrap();
        symlink(&outside, dir.join("index.jsonl")).unwrap();

        store.store_take(b.clone(), data).wait();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "don't change");
        assert!(!dir.join(format!("{}.wav", b.id)).exists());
    }
}

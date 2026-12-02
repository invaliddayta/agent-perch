//! Dictation (`web/stt.ts`). The page streams the microphone over `/api/stt`; live text comes
//! back while the user speaks and the final text right after the stop.
//!
//! The recognizer is `perch stt-worker` (or `PERCH_STT_CMD`), a child process started on the
//! first dictation and ended after `PERCH_STT_IDLE_MIN` (30) minutes without one. One decode runs
//! at a time over all takes. Wire per `perch_stt::worker`.
//!
//! Wire, one take per connection:
//!   page -> here: {type:"start",rate,client}, binary frames (s16le mono PCM), {type:"stop"}
//!   here -> page: {type:"ready"}, {type:"partial",text,takeId}, {type:"final",text,takeId,audioMs,decodeMs},
//!                 {type:"error",message}

use crate::app::App;
use crate::term::send_json;
use crate::ServerConfig;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use perch_stt::{SttClient, Take, TakeStatus};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Mutex};

const MAX_SECONDS: usize = 960; // the page stops at 900 (15 min)
const RATES: [u32; 8] = [8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000];

#[derive(Debug, Clone)]
pub struct Reply {
    pub text: String,
    pub ms: u64,
}

type Pending = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Reply, String>>>>>;

struct Proc {
    child: Child,
    stdin: ChildStdin,
    epoch: u64,
}

#[derive(Default)]
struct State {
    proc: Option<Proc>,
    epoch: u64,
    sessions: usize,
    idle: Option<tokio::task::JoinHandle<()>>,
}

/// The recognizer process: started on demand, one decode at a time, ended when idle.
pub struct Recognizer {
    cmd: Vec<String>,
    model: String,
    idle: Duration,
    status_path: std::path::PathBuf,
    st: Mutex<State>,
    /// Serialises decodes (TS: the promise queue). Owned across spawned RPC tasks so aborting a
    /// partial never leaves a half-written PCM frame on the worker's stdin.
    queue: Arc<Mutex<()>>,
    pending: Pending,
    next: std::sync::atomic::AtomicU64,
}

impl Recognizer {
    pub fn new(cfg: &ServerConfig, home: &std::path::Path) -> Self {
        Self {
            cmd: cfg.stt_cmd.clone(),
            model: cfg.stt_model.to_string_lossy().into_owned(),
            idle: cfg.stt_idle,
            status_path: home.join("stt-status.json"),
            st: Mutex::new(State::default()),
            queue: Arc::new(Mutex::new(())),
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn record_status(&self, ok: bool, device: Option<&str>, error: Option<&str>) {
        if self.status_path.parent().is_some_and(std::path::Path::is_dir) {
            let mut obj = json!({
                "ok": ok,
                "at": perch_core::fs_util::now_ms(),
                "model": self.model,
            });
            if let Some(d) = device {
                obj["device"] = json!(d);
            }
            if let Some(e) = error {
                obj["error"] = json!(e);
            }
            let _ = perch_core::fs_util::write_json(&self.status_path, &obj);
        }
    }

    /// A take begins: start the process if needed.
    pub async fn open(self: &Arc<Self>) -> Result<(), String> {
        {
            let mut st = self.st.lock().await;
            st.sessions += 1;
            if let Some(t) = st.idle.take() {
                t.abort();
            }
        }
        self.start().await
    }

    pub async fn close(self: &Arc<Self>) {
        let mut st = self.st.lock().await;
        st.sessions = st.sessions.saturating_sub(1);
        self.touch(&mut st);
    }

    fn touch(self: &Arc<Self>, st: &mut State) {
        if let Some(t) = st.idle.take() {
            t.abort();
        }
        if st.sessions == 0 && st.proc.is_some() {
            let me = self.clone();
            let wait = self.idle;
            st.idle = Some(tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                me.stop("idle").await;
            }));
        }
    }

    pub async fn stop(&self, why: &str) {
        let mut st = self.st.lock().await;
        if let Some(t) = st.idle.take() {
            t.abort();
        }
        if let Some(mut p) = st.proc.take() {
            println!("stt: recognizer ended ({why})");
            let _ = p.child.start_kill();
            tokio::spawn(async move {
                let _ = p.child.wait().await;
            });
        }
    }

    async fn start(&self) -> Result<(), String> {
        let mut st = self.st.lock().await;
        if st.proc.is_some() {
            return Ok(());
        }
        let t = std::time::Instant::now();
        let Some((prog, args)) = self.cmd.split_first() else {
            let msg = "speech recognizer not installed: no command".to_string();
            eprintln!("stt: GPU recognizer failed to start: {msg}");
            self.record_status(false, None, Some(&msg));
            return Err(msg);
        };
        let mut child = match tokio::process::Command::new(prog)
            .args(args)
            .env("PERCH_STT_MODEL", &self.model)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("speech recognizer not installed: {e} (run scripts/prepare-stt.sh)");
                eprintln!("stt: GPU recognizer failed to start: {msg}");
                self.record_status(false, None, Some(&msg));
                return Err(msg);
            }
        };
        let stdin = child.stdin.take().expect("stdin");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        // The first line: {ready} or {fatal}.
        let first = match lines.next_line().await {
            Ok(Some(l)) => serde_json::from_str::<Value>(&l).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        if first.get("ready").and_then(Value::as_bool) != Some(true) {
            let _ = child.start_kill();
            let code = child.wait().await.ok().and_then(|s| s.code());
            let msg = first
                .get("fatal")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| match code {
                    Some(c) if first.is_null() => format!("the speech recognizer stopped (exit {c})"),
                    _ => "the speech recognizer did not start".into(),
                });
            eprintln!("stt: GPU recognizer failed to start: {msg}");
            self.record_status(false, None, Some(&msg));
            return Err(msg);
        }
        let dev = first.get("device").and_then(Value::as_str);
        self.record_status(true, dev, None);
        println!("stt: recognizer ready in {} ms (pid {})", t.elapsed().as_millis(), child.id().unwrap_or(0));
        st.epoch += 1;
        let epoch = st.epoch;
        let pending = self.pending.clone();
        tokio::spawn(async move {
            while let Ok(Some(l)) = lines.next_line().await {
                let Ok(m) = serde_json::from_str::<Value>(&l) else {
                    eprintln!("stt: invalid recognizer reply");
                    continue;
                };
                let Some(id) = m.get("id").and_then(Value::as_u64) else { continue };
                let Some(tx) = pending.lock().unwrap().remove(&id) else { continue };
                let _ = tx.send(match m.get("error").and_then(Value::as_str) {
                    Some(e) => Err(e.to_string()),
                    None => Ok(Reply {
                        text: m.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                        ms: m.get("ms").and_then(Value::as_f64).unwrap_or(0.0) as u64,
                    }),
                });
            }
            // The process ended: fail everything in flight (their senders drop).
            pending.lock().unwrap().clear();
        });
        st.proc = Some(Proc { child, stdin, epoch });
        Ok(())
    }

    /// Text for the audio so far. Decodes are queued: one at a time over all takes.
    ///
    /// Cancellation-safe: if a caller aborts while waiting for its turn, nothing is written to the
    /// worker; once its turn starts, the write + reply await runs in a detached task holding the
    /// queue lock so worker stdin framing can never desync on partial abort.
    pub async fn decode(self: &Arc<Self>, pcm: Arc<[u8]>, rate: u32) -> Result<Reply, String> {
        let turn = self.queue.clone().lock_owned().await;
        let me = Arc::clone(self);
        let task = tokio::spawn(async move {
            let _turn = turn;
            me.start().await?;
            let id = me.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            me.pending.lock().unwrap().insert(id, tx);
            let header = format!("{}\n", json!({ "id": id, "rate": rate, "bytes": pcm.len() }));
            let (wrote, epoch) = {
                let mut st = me.st.lock().await;
                let Some(p) = st.proc.as_mut() else {
                    me.pending.lock().unwrap().remove(&id);
                    return Err("the speech recognizer stopped".to_string());
                };
                let r = async {
                    p.stdin.write_all(header.as_bytes()).await?;
                    p.stdin.write_all(&pcm).await?;
                    p.stdin.flush().await
                }
                .await;
                (r, p.epoch)
            };
            let died = |st: &mut State| {
                if st.proc.as_ref().is_some_and(|p| p.epoch == epoch)
                    && let Some(mut p) = st.proc.take()
                {
                    let _ = p.child.start_kill();
                }
            };
            if wrote.is_err() {
                me.pending.lock().unwrap().remove(&id);
                died(&mut *me.st.lock().await);
                return Err("the speech recognizer stopped".to_string());
            }
            match rx.await {
                Ok(r) => r,
                Err(_) => {
                    died(&mut *me.st.lock().await);
                    Err("the speech recognizer stopped".to_string())
                }
            }
        });
        task.await
            .unwrap_or_else(|_| Err("the speech recognizer stopped".to_string()))
    }
}

struct TakeState {
    rate: u32,
    pcm: Vec<u8>,
    take: Option<(String, u64, SttClient)>,
    opened: bool,
    stopped: bool,
    decoded_at: usize,
    last_partial: String,
    last_sent_partial: String,
}

fn take_of(d: &TakeState, status: TakeStatus, raw: Option<String>, ms: Option<u64>) -> Option<Take> {
    let (id, started, client) = d.take.clone()?;
    Some(Take { id, started_at: started, ended_at: perch_core::fs_util::now_ms(), rate: d.rate, client, status, raw_text: raw, decode_ms: ms, last_partial: d.last_partial.clone() })
}

/// One take per websocket.
pub async fn run(app: Arc<App>, mut ws: WebSocket) {
    let rec = app.stt.clone();
    let mut d = TakeState { rate: 16000, pcm: Vec::new(), take: None, opened: false, stopped: false, decoded_at: 0, last_partial: String::new(), last_sent_partial: String::new() };
    // A partial decode in flight: (bytes covered, reply).
    let mut partial: Option<(usize, tokio::task::JoinHandle<Result<Reply, String>>)> = None;
    let mut next_partial: Option<tokio::time::Instant> = None;
    let mut stop = app.shutdown.subscribe();
    let idle = crate::term::IDLE;
    loop {
        let wake = next_partial.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            msg = tokio::time::timeout(idle, ws.recv()) => {
                let Ok(Some(Ok(msg))) = msg else { break };
                match msg {
                    Message::Binary(b) => {
                        if d.take.is_some() && !d.stopped {
                            let room = (MAX_SECONDS * d.rate as usize * 2).saturating_sub(d.pcm.len());
                            let n = (b.len() & !1).min(room);
                            d.pcm.extend_from_slice(&b[..n]);
                        }
                    }
                    Message::Text(t) => {
                        let Ok(m) = serde_json::from_str::<Value>(&t) else { continue };
                        match m.get("type").and_then(Value::as_str) {
                            Some("start") if d.take.is_none() && !d.stopped => {
                                let r = js_number(m.get("rate"));
                                let rate = if r == 0.0 || r.is_nan() { 16000.0 } else { r.round() };
                                if !RATES.iter().any(|&x| x as f64 == rate) {
                                    send_json(&mut ws, json!({ "type": "error", "message": format!("unsupported sample rate {}", js_num_text(rate)) })).await;
                                    continue;
                                }
                                d.rate = rate as u32;
                                let client = match m.get("client").and_then(Value::as_str) {
                                    Some("android") => SttClient::Android,
                                    Some("web") => SttClient::Web,
                                    _ => SttClient::Unknown,
                                };
                                d.take = Some((perch_core::fs_util::uuid_v4(), perch_core::fs_util::now_ms(), client));
                                d.opened = true;
                                if let Err(e) = rec.open().await {
                                    interrupt(&app, &mut d, TakeStatus::Error);
                                    send_json(&mut ws, json!({ "type": "error", "message": e })).await;
                                    let _ = ws.send(Message::Close(Some(CloseFrame { code: 1000, reason: "".into() }))).await; // as Bun ws.close()
                                    break;
                                }
                                if !send_json(&mut ws, json!({ "type": "ready" })).await { break }
                                next_partial = Some(tokio::time::Instant::now() + Duration::from_millis(600));
                            }
                            Some("stop") if d.take.is_some() && !d.stopped => {
                                d.stopped = true;
                                if let Some((_, h)) = partial.take() { h.abort(); }
                                let pcm_vec = std::mem::take(&mut d.pcm);
                                let pcm_len = pcm_vec.len();
                                let pcm: Arc<[u8]> = Arc::from(pcm_vec);
                                let r = if pcm.is_empty() {
                                    Ok(Reply { text: String::new(), ms: 0 })
                                } else {
                                    // A recognizer that died mid-decode is started again: try once more.
                                    match rec.decode(Arc::clone(&pcm), d.rate).await {
                                        Ok(r) => Ok(r),
                                        Err(_) => rec.decode(Arc::clone(&pcm), d.rate).await,
                                    }
                                };
                                match r {
                                    Ok(r) => {
                                        // Raw STT stays logged unnormalised in index.jsonl for future eval.
                                        if let Some(t) = take_of(&d, TakeStatus::Final, Some(r.text.clone()), Some(r.ms)) {
                                            app.dictation.store_take(t, pcm.to_vec());
                                        }
                                        let text = perch_stt::normalize_jargon(&r.text);
                                        let audio_ms = (pcm_len as f64 * 500.0 / d.rate as f64).round() as u64;
                                        send_json(&mut ws, json!({ "type": "final", "text": text, "takeId": d.take.as_ref().map(|t| t.0.clone()), "audioMs": audio_ms, "decodeMs": r.ms })).await;
                                    }
                                    Err(e) => {
                                        if let Some(t) = take_of(&d, TakeStatus::Error, None, None) {
                                            app.dictation.store_take(t, pcm.to_vec());
                                        }
                                        send_json(&mut ws, json!({ "type": "error", "message": e })).await;
                                    }
                                }
                                let _ = ws.send(Message::Close(Some(CloseFrame { code: 1000, reason: "".into() }))).await; // as Bun ws.close()
                                break;
                            }
                            _ => {}
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            _ = tokio::time::sleep_until(wake), if next_partial.is_some() && partial.is_none() => {
                // Partials re-decode the whole take whenever half a second of new audio arrived, at
                // most every max(0.6 s, 2 × the last decode).
                next_partial = None;
                if d.pcm.len() - d.decoded_at < d.rate as usize {
                    next_partial = Some(tokio::time::Instant::now() + Duration::from_millis(600));
                } else {
                    let (r, pcm, rate) = (rec.clone(), Arc::<[u8]>::from(d.pcm.as_slice()), d.rate);
                    let len = pcm.len();
                    partial = Some((len, tokio::spawn(async move { r.decode(pcm, rate).await })));
                }
            }
            res = async { (&mut partial.as_mut().unwrap().1).await }, if partial.is_some() => {
                let (n, _) = partial.take().unwrap();
                match res {
                    Ok(Ok(r)) => {
                        d.decoded_at = n;
                        if r.text != d.last_partial {
                            d.last_partial = r.text.clone();
                            let text = perch_stt::normalize_jargon(&r.text);
                            if text != d.last_sent_partial {
                                d.last_sent_partial = text.clone();
                                if !send_json(&mut ws, json!({ "type": "partial", "text": text, "takeId": d.take.as_ref().map(|t| t.0.clone()) })).await { break }
                            }
                        }
                        next_partial = Some(tokio::time::Instant::now() + Duration::from_millis(600.max(2 * r.ms)));
                    }
                    Ok(Err(e)) => {
                        // A lost partial is not worth ending the take for.
                        eprintln!("stt: partial failed: {e}");
                        next_partial = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    }
                    Err(_) => {}
                }
            }
            _ = stop.changed() => break,
        }
    }
    if let Some((_, h)) = partial.take() {
        h.abort();
    }
    interrupt(&app, &mut d, TakeStatus::Interrupted);
    if d.opened {
        rec.close().await;
    }
}

fn interrupt(app: &App, d: &mut TakeState, status: TakeStatus) {
    if d.stopped {
        return; // explicit stop owns the take even if the socket closes during decode
    }
    d.stopped = true;
    if !d.pcm.is_empty()
        && let Some(t) = take_of(d, status, None, None)
    {
        app.dictation.store_take(t, std::mem::take(&mut d.pcm));
    }
}

fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => *b as u8 as f64,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() { 0.0 } else { t.parse().unwrap_or(f64::NAN) }
        }
        _ => f64::NAN,
    }
}

fn js_num_text(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e21 { format!("{}", v as i64) } else { format!("{v}") }
}

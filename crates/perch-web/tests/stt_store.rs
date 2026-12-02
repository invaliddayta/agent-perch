//! Port of TS `test/e2e-stt-store.ts`: WAV -> dashboard websocket -> private corpus; the sends
//! (chat, worker draft, question answer) join their takes; training manifest and export.
//! The fake recognizer path runs always. The real-model mode (TS: `bun test/e2e-stt-store.ts
//! clip.wav`) is the ignored test below: `PERCH_STT_E2E_WAV=clip.wav PERCH_STT_CMD=... cargo test
//! -p perch-web --test stt_store -- --ignored`.

mod common;
use common::*;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

/// Same protocol as `perch stt-worker`; answers "<seconds> s at <rate>" (TS fake-recognizer.ts).
const FAKE: &str = r#"
import json, sys
print(json.dumps({"ready": True, "loadMs": 1}), flush=True)
inp = sys.stdin.buffer
while True:
    line = inp.readline()
    if not line: break
    h = json.loads(line)
    inp.read(h["bytes"])
    print(json.dumps({"id": h["id"], "text": "%.1f s at %d" % (h["bytes"] / 2 / h["rate"], h["rate"]), "ms": 20}), flush=True)
"#;

/// A 1 s mono s16le 16 kHz sine WAV.
fn fixture() -> Vec<u8> {
    let (rate, size) = (16000u32, 32000u32);
    let mut b = perch_stt::wav_header(size, rate).to_vec();
    for i in 0..size / 2 {
        b.extend_from_slice(&((4000.0 * (i as f64 / 8.0).sin()).round() as i16).to_le_bytes());
    }
    b
}

/// (rate, pcm) of a mono 16-bit PCM WAV.
fn wav(w: &[u8]) -> (u32, Vec<u8>) {
    assert_eq!(&w[0..4], b"RIFF");
    let u16le = |o: usize| u16::from_le_bytes([w[o], w[o + 1]]);
    let u32le = |o: usize| u32::from_le_bytes(w[o..o + 4].try_into().unwrap());
    let mut rate = 0;
    let mut off = 12;
    while off + 8 <= w.len() {
        let (tag, len) = (&w[off..off + 4], u32le(off + 4) as usize);
        if tag == b"fmt " {
            assert_eq!((u16le(off + 8), u16le(off + 10), u16le(off + 22)), (1, 1, 16));
            rate = u32le(off + 12);
        }
        if tag == b"data" {
            return (rate, w[off + 8..off + 8 + len].to_vec());
        }
        off += 8 + len + (len & 1);
    }
    panic!("no PCM");
}

/// One take over /api/stt: start, the PCM in rate/5-byte frames, then stop (or a close when
/// `cancel`); the final message.
fn send_wav(addr: SocketAddr, pcm: &[u8], rate: u32, client: &str, cancel: bool) -> Option<Value> {
    let origin = format!("http://{addr}");
    let mut ws = Ws::connect(addr, "/api/stt", Some(&origin)).unwrap();
    ws.text(&json!({ "type": "start", "rate": rate, "client": client }).to_string());
    assert_eq!(ws.next_json(), Some(json!({ "type": "ready" })));
    for c in pcm.chunks(rate as usize / 5) {
        ws.binary(c);
    }
    if cancel {
        ws.close();
        return None;
    }
    ws.text(r#"{"type":"stop"}"#);
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        match ws.next_json() {
            Some(m) if m["type"] == "final" => {
                assert!(m["takeId"].as_str().is_some_and(|t| !t.is_empty()) && m["text"].as_str().is_some_and(|t| !t.is_empty()), "not a completed, non-empty take: {m}");
                return Some(m);
            }
            Some(_) => continue,
            None => break,
        }
    }
    panic!("no final message");
}

fn rows(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("index.jsonl")).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

async fn run(input: Option<Vec<u8>>, stt_cmd: Vec<String>) {
    let s = serve_with(move |_, cfg, opts| {
        write(&opts.home.join("settings.json"), r#"{"stt":{"keepAudio":true}}"#);
        cfg.stt_cmd = stt_cmd;
    })
    .await;
    let (addr, home) = (s.addr, s.home.clone());
    let dir = home.join("perch-dictation");
    let input = input.unwrap_or_else(fixture);
    let (rate, pcm) = wav(&input);
    let origin = s.url("");
    let post = |path: &str, body: Value| {
        let (url, origin) = (s.url(path), origin.clone());
        async move { client().post(url).header("origin", origin).json(&body).send().await.unwrap().status().as_u16() }
    };
    let take = |client: &'static str, cancel: bool| {
        let pcm = pcm.clone();
        tokio::task::spawn_blocking(move || send_wav(addr, &pcm, rate, client, cancel))
    };

    let a = take("web", false).await.unwrap().unwrap();
    assert_eq!(post("/api/chat", json!({ "text": "edited chat", "takeIds": [a["takeId"]] })).await, 200);
    let b = take("android", false).await.unwrap().unwrap();
    let c = take("android", false).await.unwrap().unwrap();
    assert_eq!(post("/api/chat", json!({ "text": "About test-worker: edited combined draft", "aboutWorker": "test-worker", "takeIds": [b["takeId"], c["takeId"]] })).await, 200);
    write(&home.join("questions/q1.json"), json!({ "id": "q1", "question": "test question", "worker": "test-worker", "ts": 1 }).to_string());
    let d = take("web", false).await.unwrap().unwrap();
    assert_eq!(post("/api/answer", json!({ "id": "q1", "text": "  edited answer  ", "takeIds": [d["takeId"]] })).await, 200);
    let e = take("web", false).await.unwrap().unwrap(); // unsent finished take
    take("web", true).await.unwrap(); // interrupted take

    let t = Instant::now();
    let r = loop {
        let r = rows(&dir);
        if r.len() == 9 {
            break r;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "corpus rows: {}", r.len());
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    for (f, client) in [(&a, "web"), (&b, "android"), (&c, "android"), (&d, "web"), (&e, "web")] {
        let take = r.iter().find(|row| row["id"] == f["takeId"]).expect("take row");
        assert_eq!(take["client"], client);
        assert_eq!(take["rate"], rate);
        assert_eq!(take["rawText"], f["text"]);
        assert_eq!(take["audioMs"], f["audioMs"]);
        assert_eq!(take["decodeMs"], f["decodeMs"]);
        assert!(take["endedAt"].as_u64() >= take["startedAt"].as_u64());
        let audio = std::fs::read(dir.join(take["audio"].as_str().unwrap())).unwrap();
        assert_eq!(wav(&audio), (rate, pcm.clone()), "byte-exact WAV");
    }
    let interrupted = r.iter().find(|row| row["status"] == "interrupted").expect("interrupted take");
    assert_eq!(interrupted["rawText"], Value::Null);
    assert_eq!(wav(&std::fs::read(dir.join(interrupted["audio"].as_str().unwrap())).unwrap()), (rate, pcm.clone()));
    let sends: Vec<Value> = r.iter().filter(|row| row["type"] == "send").map(|row| json!({ "takeIds": row["takeIds"], "sentText": row["sentText"], "to": row["to"] })).collect();
    assert_eq!(
        sends,
        vec![
            json!({ "takeIds": [a["takeId"]], "sentText": "edited chat", "to": { "kind": "chat" } }),
            json!({ "takeIds": [b["takeId"], c["takeId"]], "sentText": "About test-worker: edited combined draft", "to": { "kind": "worker", "worker": "test-worker" } }),
            json!({ "takeIds": [d["takeId"]], "sentText": "edited answer", "to": { "kind": "answer", "questionId": "q1", "worker": "test-worker" } }),
        ]
    );
    // `perch corpus manifest train.jsonl --candidates` and `perch corpus export <id> review.wav`
    // (the CLI is a thin wrapper over these; TS ran scripts/dictation-corpus.py).
    let (n, file) = perch_stt::write_manifest(&dir, "train.jsonl", true).unwrap();
    let training: Vec<Value> = std::fs::read_to_string(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(n, 2);
    assert_eq!(training.iter().map(|t| t["id"].clone()).collect::<Vec<_>>(), vec![a["takeId"].clone(), d["takeId"].clone()]);
    assert_eq!(training.iter().map(|t| t["sentText"].clone()).collect::<Vec<_>>(), vec![json!("edited chat"), json!("edited answer")]);
    let exported = perch_stt::export_take(&dir, e["takeId"].as_str().unwrap(), "review.wav").unwrap();
    assert_eq!(wav(&std::fs::read(exported).unwrap()), (rate, pcm));
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wav_to_corpus_send_join_and_export() {
    isolate();
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("fake.py");
    std::fs::write(&fake, FAKE).unwrap();
    run(None, vec!["python3".into(), fake.to_string_lossy().into_owned()]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real model: needs PERCH_STT_E2E_WAV (a speech clip) and PERCH_STT_CMD/PERCH_STT_MODEL"]
async fn real_model_wav_to_corpus() {
    isolate();
    let wav = std::env::var("PERCH_STT_E2E_WAV").expect("PERCH_STT_E2E_WAV");
    let cmd = std::env::var("PERCH_STT_CMD").map(|c| c.split_whitespace().map(String::from).collect()).unwrap_or_else(|_| vec!["perch".into(), "stt-worker".into()]);
    run(Some(std::fs::read(wav).unwrap()), cmd).await;
}

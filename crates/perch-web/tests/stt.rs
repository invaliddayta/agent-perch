//! Dictation over /api/stt with a fake recognizer speaking the `perch stt-worker` protocol
//! (ports `test/stt.ts` + `test/fake-recognizer`).

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

const FAKE: &str = r#"
import json, os, sys
open(os.environ["FAKE_PID_FILE"], "w").write(str(os.getpid()))
if os.environ.get("PERCH_STT_MODEL", "").endswith("broken"):
    print(json.dumps({"fatal": "no speech model in broken"}), flush=True); sys.exit(1)
print(json.dumps({"ready": True, "loadMs": 1}), flush=True)
inp = sys.stdin.buffer
while True:
    line = inp.readline()
    if not line: break
    h = json.loads(line)
    data = inp.read(h["bytes"])
    print(json.dumps({"id": h["id"], "text": "heard %d at %d" % (len(data), h["rate"]), "ms": 5}), flush=True)
"#;

fn fake(dir: &Path) -> Vec<String> {
    let p = dir.join("fake.py");
    std::fs::write(&p, FAKE).unwrap();
    vec!["python3".into(), p.to_string_lossy().into_owned()]
}

fn pid_alive(pid_file: &Path) -> bool {
    std::fs::read_to_string(pid_file).ok().and_then(|p| p.trim().parse::<u32>().ok()).is_some_and(|p| {
        // a zombie is gone for our purposes
        std::fs::read_to_string(format!("/proc/{p}/stat")).is_ok_and(|s| !s.contains(") Z "))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dictation_take() {
    isolate();
    let pdir = tempfile::tempdir().unwrap();
    let pid_file = pdir.path().join("pid");
    let cmd = fake(pdir.path());
    let pf = pid_file.clone();
    let s = serve_with(move |_, cfg, opts| {
        write(&opts.home.join("settings.json"), r#"{"stt":{"keepAudio":true}}"#);
        cfg.stt_cmd = vec!["env".into(), format!("FAKE_PID_FILE={}", pf.display()), cmd[0].clone(), cmd[1].clone()];
        cfg.stt_idle = Duration::from_millis(300);
    })
    .await;
    let addr = s.addr;
    let home = s.home.clone();
    let final_msg = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        ws.text(&json!({"type":"start","rate":12345}).to_string());
        assert_eq!(ws.next_json().unwrap(), json!({"type":"error","message":"unsupported sample rate 12345"}));
        ws.text(&json!({"type":"start","rate":16000,"client":"web"}).to_string());
        assert_eq!(ws.next_json().unwrap(), json!({"type":"ready"}));
        ws.binary(&vec![1u8; 32001]); // odd: the last byte is dropped
        let p = ws.next_json().unwrap();
        assert_eq!(p["type"], "partial");
        assert_eq!(p["text"], "heard 32000 at 16000");
        ws.binary(&[2u8; 16000]);
        ws.text(r#"{"type":"stop"}"#);
        let mut f = ws.next_json().unwrap();
        while f["type"] == "partial" {
            f = ws.next_json().unwrap();
        }
        f
    })
    .await
    .unwrap();
    assert_eq!(final_msg["type"], "final");
    assert_eq!(final_msg["text"], "heard 48000 at 16000");
    assert_eq!(final_msg["audioMs"], 1500);
    assert_eq!(final_msg["decodeMs"], 5);
    let take = final_msg["takeId"].as_str().unwrap().to_string();
    assert!(perch_stt::is_valid_take_id(&take));
    // The take is kept (WAV + index row).
    let t = Instant::now();
    let idx = home.join("perch-dictation/index.jsonl");
    while !std::fs::read_to_string(&idx).is_ok_and(|x| x.contains(&take)) {
        assert!(t.elapsed() < Duration::from_secs(5), "take not stored");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A chat that used the take links it.
    let r = client().post(s.url("/api/chat")).json(&json!({"text":"heard","takeIds":[take]})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    // The recognizer goes away when idle.
    let t = Instant::now();
    while pid_alive(&pid_file) {
        assert!(t.elapsed() < Duration::from_secs(5), "recognizer still running after idle");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recognizer_errors() {
    isolate();
    // Not installed.
    let s = serve().await;
    let addr = s.addr;
    let m = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        ws.text(r#"{"type":"start"}"#);
        ws.next_json().unwrap()
    })
    .await
    .unwrap();
    assert_eq!(m["type"], "error");
    assert!(m["message"].as_str().unwrap().starts_with("speech recognizer not installed: "), "{m}");
    s.stop().await;

    // Fatal at load.
    let pdir = tempfile::tempdir().unwrap();
    let cmd = fake(pdir.path());
    let pid_file = pdir.path().join("pid2");
    let s = serve_with(move |_, cfg, _| {
        cfg.stt_cmd = vec!["env".into(), format!("FAKE_PID_FILE={}", pid_file.display()), cmd[0].clone(), cmd[1].clone()];
        cfg.stt_model = "/x/broken".into();
    })
    .await;
    let addr = s.addr;
    let m: Value = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        ws.text(r#"{"type":"start"}"#);
        ws.next_json().unwrap()
    })
    .await
    .unwrap();
    assert_eq!(m, json!({"type":"error","message":"no speech model in broken"}));
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn frames_over_1_mib_close_the_socket() {
    isolate();
    let s = serve().await;
    let addr = s.addr;
    let ended = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        // Just under the limit: the socket stays open and answers.
        ws.binary(&vec![0u8; (1 << 20) - 64]);
        ws.text(r#"{"type":"start"}"#);
        assert_eq!(ws.next_json().unwrap()["type"], "error");
        ws.binary(&vec![0u8; (1 << 20) + 16]);
        loop {
            match ws.next() {
                Some(Frame::Close(_)) | None => return true,
                Some(_) => continue,
            }
        }
    })
    .await
    .unwrap();
    assert!(ended);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dictation_normalizes_wire_text_but_logs_raw_stt() {
    isolate();
    let pdir = tempfile::tempdir().unwrap();
    let script = pdir.path().join("fake_jargon.py");
    std::fs::write(
        &script,
        r#"
import json, sys
print(json.dumps({"ready": True, "loadMs": 1}), flush=True)
inp = sys.stdin.buffer
while True:
    line = inp.readline()
    if not line: break
    h = json.loads(line)
    inp.read(h["bytes"])
    print(json.dumps({"id": h["id"], "text": "check t mux and purge on the perch agent", "ms": 4}), flush=True)
"#,
    )
    .unwrap();
    let cmd = vec!["python3".to_string(), script.to_string_lossy().into_owned()];
    let s = serve_with(move |_, cfg, opts| {
        write(&opts.home.join("settings.json"), r#"{"stt":{"keepAudio":true}}"#);
        cfg.stt_cmd = cmd.clone();
        cfg.stt_idle = Duration::from_secs(5);
    })
    .await;
    let addr = s.addr;
    let home = s.home.clone();
    let (partial_msg, final_msg) = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        ws.text(r#"{"type":"start","rate":16000,"client":"web"}"#);
        assert_eq!(ws.next_json().unwrap(), json!({"type":"ready"}));
        ws.binary(&vec![1u8; 32000]);
        let p = ws.next_json().unwrap();
        ws.text(r#"{"type":"stop"}"#);
        let mut f = ws.next_json().unwrap();
        while f["type"] == "partial" {
            f = ws.next_json().unwrap();
        }
        (p, f)
    })
    .await
    .unwrap();
    assert_eq!(partial_msg["type"], "partial");
    assert_eq!(partial_msg["text"], "check tmux and Perch on the perch agent");
    assert_eq!(final_msg["type"], "final");
    assert_eq!(final_msg["text"], "check tmux and Perch on the perch agent");

    let take_id = final_msg["takeId"].as_str().unwrap().to_string();
    let idx = home.join("perch-dictation/index.jsonl");
    let t = Instant::now();
    let row = loop {
        if let Ok(text) = std::fs::read_to_string(&idx)
            && let Some(line) = text.lines().find(|l| l.contains(&take_id))
        {
            break serde_json::from_str::<Value>(line).unwrap();
        }
        assert!(t.elapsed() < Duration::from_secs(5), "take not stored");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Raw STT must stay unnormalised in the dictation corpus for future eval.
    assert_eq!(row["rawText"], "check t mux and purge on the perch agent");
    assert_eq!(row["lastPartial"], "check t mux and purge on the perch agent");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dictation_accepts_180s_take() {
    isolate();
    let pdir = tempfile::tempdir().unwrap();
    let pid_file = pdir.path().join("pid_180s");
    let cmd = fake(pdir.path());
    let pf = pid_file.clone();
    let s = serve_with(move |_, cfg, _| {
        cfg.stt_cmd = vec![
            "env".into(),
            format!("FAKE_PID_FILE={}", pf.display()),
            cmd[0].clone(),
            cmd[1].clone(),
        ];
        cfg.stt_idle = Duration::from_secs(5);
    })
    .await;
    let addr = s.addr;
    // 180 s at 16 kHz mono s16le = 5,760,000 bytes (> old 120 s cap of 3,840,000 bytes).
    let total_bytes = 180usize * 16_000 * 2;
    let final_msg = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        ws.text(r#"{"type":"start","rate":16000,"client":"web"}"#);
        assert_eq!(ws.next_json().unwrap(), json!({"type":"ready"}));
        let chunk = vec![0u8; 512 * 1024];
        let mut sent = 0;
        while sent < total_bytes {
            let n = (total_bytes - sent).min(chunk.len());
            ws.binary(&chunk[..n]);
            sent += n;
        }
        ws.text(r#"{"type":"stop"}"#);
        let mut f = ws.next_json().unwrap();
        while f["type"] == "partial" {
            f = ws.next_json().unwrap();
        }
        f
    })
    .await
    .unwrap();
    assert_eq!(final_msg["type"], "final");
    assert_eq!(final_msg["audioMs"], 180_000);
    assert_eq!(final_msg["text"], format!("heard {total_bytes} at 16000"));
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dictation_accepts_600s_take() {
    isolate();
    let pdir = tempfile::tempdir().unwrap();
    let pid_file = pdir.path().join("pid_600s");
    let cmd = fake(pdir.path());
    let pf = pid_file.clone();
    let s = serve_with(move |_, cfg, _| {
        cfg.stt_cmd = vec![
            "env".into(),
            format!("FAKE_PID_FILE={}", pf.display()),
            cmd[0].clone(),
            cmd[1].clone(),
        ];
        cfg.stt_idle = Duration::from_secs(5);
    })
    .await;
    let addr = s.addr;
    // 600 s (10 min) at 16 kHz mono s16le = 19,200,000 bytes (> old 240 s cap).
    let total_bytes = 600usize * 16_000 * 2;
    let final_msg = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        ws.text(r#"{"type":"start","rate":16000,"client":"web"}"#);
        assert_eq!(ws.next_json().unwrap(), json!({"type":"ready"}));
        let chunk = vec![0u8; 512 * 1024];
        let mut sent = 0;
        while sent < total_bytes {
            let n = (total_bytes - sent).min(chunk.len());
            ws.binary(&chunk[..n]);
            sent += n;
        }
        ws.text(r#"{"type":"stop"}"#);
        let mut f = ws.next_json().unwrap();
        while f["type"] == "partial" {
            f = ws.next_json().unwrap();
        }
        f
    })
    .await
    .unwrap();
    assert_eq!(final_msg["type"], "final");
    assert_eq!(final_msg["audioMs"], 600_000);
    assert_eq!(final_msg["text"], format!("heard {total_bytes} at 16000"));
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_while_large_partial_in_flight_never_corrupts_worker_stdin() {
    isolate();
    let pdir = tempfile::tempdir().unwrap();
    let pid_file = pdir.path().join("pid_inflight");
    let script = pdir.path().join("slow_strict.py");
    std::fs::write(
        &script,
        r#"
import json, os, sys, time
open(os.environ["FAKE_PID_FILE"], "a").write(f"{os.getpid()}\n")
print(json.dumps({"ready": True, "loadMs": 1}), flush=True)
inp = sys.stdin.buffer
while True:
    line = inp.readline()
    if not line:
        break
    h = json.loads(line)
    assert isinstance(h, dict), f"bad header: {h!r}"
    rem = h["bytes"]
    got = 0
    while got < rem:
        chunk = inp.read(min(65536, rem - got))
        if not chunk:
            break
        got += len(chunk)
    assert got == rem, f"short read: {got} != {rem}"
    time.sleep(0.15)
    print(json.dumps({"id": h["id"], "text": f"heard {got} at {h['rate']}", "ms": 150}), flush=True)
"#,
    )
    .unwrap();
    let pf = pid_file.clone();
    let script_str = script.to_string_lossy().into_owned();
    let s = serve_with(move |_, cfg, _| {
        cfg.stt_cmd = vec![
            "env".into(),
            format!("FAKE_PID_FILE={}", pf.display()),
            "python3".into(),
            script_str.clone(),
        ];
        cfg.stt_idle = Duration::from_secs(10);
    })
    .await;
    let addr = s.addr;
    // Send ~4 MiB (> pipe buffer) across >600 ms so a partial write/decode is actively in flight
    // when stop arrives, then verify a second take reuses the exact same healthy worker PID.
    let (fin1, fin2) = tokio::task::spawn_blocking(move || {
        let mut ws = Ws::connect(addr, "/api/stt", None).unwrap();
        ws.text(r#"{"type":"start","rate":16000,"client":"web"}"#);
        assert_eq!(ws.next_json().unwrap(), json!({"type":"ready"}));
        let block = vec![0x2au8; 512 * 1024];
        for _ in 0..8 {
            ws.binary(&block);
        }
        // Wait just past the 600 ms first-partial trigger so the 4 MiB partial is in flight.
        std::thread::sleep(Duration::from_millis(650));
        ws.binary(&vec![0x11u8; 32_000]);
        ws.text(r#"{"type":"stop"}"#);
        let mut f1 = ws.next_json().unwrap();
        while f1["type"] == "partial" {
            f1 = ws.next_json().unwrap();
        }

        let mut ws2 = Ws::connect(addr, "/api/stt", None).unwrap();
        ws2.text(r#"{"type":"start","rate":16000,"client":"web"}"#);
        assert_eq!(ws2.next_json().unwrap(), json!({"type":"ready"}));
        ws2.binary(&vec![0x33u8; 32_000]);
        ws2.text(r#"{"type":"stop"}"#);
        let mut f2 = ws2.next_json().unwrap();
        while f2["type"] == "partial" {
            f2 = ws2.next_json().unwrap();
        }
        (f1, f2)
    })
    .await
    .unwrap();
    let expected1 = 8 * 512 * 1024 + 32_000;
    assert_eq!(fin1["type"], "final");
    assert_eq!(fin1["text"], format!("heard {expected1} at 16000"));
    assert_eq!(fin2["type"], "final");
    assert_eq!(fin2["text"], "heard 32000 at 16000");
    // The worker must NOT have crashed/restarted due to stdin desync.
    let pids: Vec<String> = std::fs::read_to_string(&pid_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(pids.len(), 1, "worker restarted unexpectedly: {pids:?}");
    s.stop().await;
}

//! Port of TS `test/spend-web.ts`: the dashboard listens and answers while a real spend worker
//! indexes a large (128 MiB) synthetic native log; the total uses native prices (not the stale
//! status cost); the first SSE frame carries it; peak RSS stays under budget.
mod common;

use common::TestEnv;
use serde_json::json;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

#[test]
fn spend_web_serves_while_indexing() {
    let mut env = TestEnv::new("e2e-spend-web");
    env.set("PERCH_USAGE_AUTH", &env.root.join("no-auth").to_string_lossy());
    let dir = env.home.join("agents/boss");
    std::fs::create_dir_all(dir.join("session")).unwrap();
    let session = dir.join("session/sample.jsonl");
    let mut f = std::io::BufWriter::new(std::fs::File::create(&session).unwrap());
    writeln!(f, "{}", json!({ "type": "session", "id": "fixture" })).unwrap();
    let pad = json!({ "type": "message", "message": { "role": "toolResult", "content": "x".repeat((1 << 20) - 119) } }).to_string();
    for _ in 0..128 {
        writeln!(f, "{pad}").unwrap();
    }
    writeln!(f, "{}", json!({ "id": "turn", "message": { "role": "assistant", "usage": { "cost": { "total": 6 } } }, "type": "message" })).unwrap();
    writeln!(f, "{}", json!({ "usage": { "cost": { "total": 0.5 } }, "id": "compact", "type": "compaction" })).unwrap();
    drop(f);
    std::fs::write(dir.join("status.json"), json!({ "name": "boss", "role": "boss", "state": "stopped", "sessionFile": session, "started": 0, "updated": 0, "heartbeat": 0, "cost": 999 }).to_string()).unwrap();

    let start = Instant::now();
    let web = env.web();
    let port = web.port().unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()));
    let bind_ms = start.elapsed().as_secs_f64() * 1000.0;
    let (mut waits, mut scanning, mut amount) = (Vec::new(), 0, None);
    for _ in 0..250 {
        let t = Instant::now();
        let (code, st) = common::http(port, "GET", "/api/state", None).expect("state");
        assert_eq!(code, 200);
        waits.push(t.elapsed().as_secs_f64() * 1000.0);
        let s = &st["spend"];
        if s["index"] == "scanning" {
            assert!(s["usd"].is_null(), "{s}");
            scanning += 1;
        } else {
            assert_eq!(s["index"], "ready", "{s}");
        }
        amount = s["usd"].as_f64();
        if amount.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(scanning > 0, "the listener must serve while spend accounting is still pending");
    assert_eq!(amount, Some(6.5), "native prices, not stale status cost");
    let mut sse = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    write!(sse, "GET /api/events HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\n\r\n").unwrap();
    let mut got = String::new();
    let mut buf = [0u8; 65536];
    while !got.contains("event: state\ndata: ") || !got.contains("\n\n") {
        let n = sse.read(&mut buf).expect("first SSE frame within 1 s");
        assert!(n > 0);
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    // Wait for the whole first frame.
    let body_start = got.find("event: state\ndata: ").unwrap();
    while !got[body_start..].contains("\n\n") {
        let n = sse.read(&mut buf).unwrap();
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    let first: serde_json::Value = serde_json::from_str(got[body_start + 19..].split("\n\n").next().unwrap()).unwrap();
    assert_eq!(first["spend"]["usd"], 6.5, "first SSE frame carries the total");
    drop(sse);
    let status = std::fs::read_to_string(format!("/proc/{}/status", web.child.id())).unwrap();
    let peak: u64 = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok()).unwrap();
    assert!(peak > 0 && peak < 512 * 1024, "peak RSS budget: {peak} KiB");
    let max_http = waits.iter().cloned().fold(0.0, f64::max);
    eprintln!("{}", json!({ "bindMs": bind_ms, "readyMs": start.elapsed().as_secs_f64() * 1000.0, "duringScan": scanning, "maxHttpMs": max_http, "peakKiB": peak, "amount": amount }));
}

/// Rust-only: `/api/state` gives each worker what its pi-subagents children spent
/// (`subagentCost`), beside its own `cost`; the overall total includes both.
#[test]
fn worker_card_includes_subagent_spend() {
    let mut env = TestEnv::new("e2e-spend-sub");
    env.set("PERCH_USAGE_AUTH", &env.root.join("no-auth").to_string_lossy());
    let dir = env.home.join("agents/w1");
    let session = dir.join("session/main.jsonl");
    let child = dir.join("session/main/run1/run-0/session.jsonl");
    std::fs::create_dir_all(child.parent().unwrap()).unwrap();
    let line = |id: &str, usd: f64| json!({ "id": id, "message": { "role": "assistant", "usage": { "cost": { "total": usd } } }, "type": "message" }).to_string();
    std::fs::write(&session, format!("{}\n{}\n", json!({ "type": "session", "id": "parent" }), line("p", 3.0))).unwrap();
    std::fs::write(&child, format!("{}\n{}\n", json!({ "type": "session", "id": "child" }), line("c", 1.25))).unwrap();
    std::fs::write(dir.join("status.json"), json!({ "name": "w1", "role": "worker", "state": "stopped", "sessionFile": session, "started": 0, "updated": 0, "heartbeat": 0, "cost": 3 }).to_string()).unwrap();
    let web = env.web();
    let port = web.port().unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (_, st) = common::http(port, "GET", "/api/state", None).expect("state");
        if st["spend"]["usd"].as_f64().is_some() {
            assert_eq!(st["spend"]["usd"], 4.25, "{}", st["spend"]);
            let w = st["workers"].as_array().unwrap().iter().find(|w| w["name"] == "w1").expect("w1").clone();
            assert_eq!((w["cost"].as_f64(), w["subagentCost"].as_f64()), (Some(3.0), Some(1.25)), "{w}");
            break;
        }
        assert!(Instant::now() < deadline, "spend never became ready");
        std::thread::sleep(Duration::from_millis(50));
    }
}

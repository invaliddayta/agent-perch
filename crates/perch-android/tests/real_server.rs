//! The phone engine against the **real** Rust perch-web server (not the fake relay of the other
//! tests): the routes, JSON shapes and status codes both sides were ported to separately have to
//! fit together. One server on 127.0.0.1:0 with a temp PERCH_HOME, no background work.
//!
//! - key hand-over: `keysPost` lands in `/api/vault/phone` and the server serves it back;
//! - push: `/api/push` SSE delivers a queued approval as a notification with an approve action,
//!   the engine's `notified` receipt and its `running` install report reach the server, and the
//!   approval's end closes the notification;
//! - approval: a test request queued through the server's own `POST /api/approvals` is approved in
//!   the app with one fingerprint; the server stores the signed answer, which verifies under the
//!   phone's answer key and carries the dummy value.

mod common;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use common::*;
use p256::ecdsa::SigningKey;
use p256::elliptic_curve::Generate as _;
use p256::pkcs8::EncodePublicKey;
use perch_android::crypto::{open_answer, verify};
use perch_android::http::Http;
use perch_android::util::{b64, hex, random_bytes, unb64};
use perch_android::{Config, Engine};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Server {
    url: String,
    home: std::path::PathBuf,
    rt: tokio::runtime::Runtime,
    running: Option<perch_web::Running>,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(r) = self.running.take() {
            self.rt.block_on(r.shutdown());
        }
    }
}

fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn server() -> Server {
    // SAFETY: the only test in this binary; set before the server's threads start.
    unsafe {
        std::env::set_var("PERCH_TMUX_SOCKET", format!("perch-test-{}-android", std::process::id()));
        std::env::set_var("PI_CODING_AGENT_DIR", "/nonexistent-perch-test");
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    write(&home.join("settings.json"), r#"{"userName":"Tester"}"#);
    let dist = dir.path().join("dist");
    write(&dist.join("index.html"), "<!doctype html><title>perch</title>");
    write(&dist.join("assets/main-1a2b3c4d.js"), "x");
    write(&dist.join("assets/perch_ui_bg.0123abcd.wasm"), "\0asm");
    write(&dist.join("sw.js"), "x");
    let mut cfg = perch_web::ServerConfig::from_env(&home);
    cfg.public_url = None;
    cfg.tls_domain = None;
    cfg.tls_fetch = false;
    cfg.version = Some("test".into());
    cfg.stt_cmd = vec!["/nonexistent-stt".into()];
    cfg.push_heartbeat = Duration::from_secs(120);
    cfg.subagent_runs = home.join("runs");
    cfg.job_state = home.join("jobs");
    cfg.job_units = None;
    cfg.telemetry_dir = home.join("telemetry");
    cfg.background = false;
    cfg.usage_offline = true;
    let opts = perch_web::WebOptions {
        home: home.clone(),
        dist,
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        tls: None,
        hostnames: vec![],
    };
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let running = rt.block_on(perch_web::start(opts, cfg)).unwrap();
    let url = format!("http://{}/", running.addrs[0]);
    Server { url, home, rt, running: Some(running), _dir: dir }
}

/// A plain call to the server, as an approval daemon or the dashboard would make it.
fn api(s: &Server, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let addr = s.url.trim_start_matches("http://").trim_end_matches('/');
    let body = body.map(Value::to_string).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    std::io::Write::write_all(&mut c, req.as_bytes()).unwrap();
    let mut out = String::new();
    std::io::Read::read_to_string(&mut c, &mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    let raw = out.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    // A chunked body here is one chunk: strip the size lines.
    let text: String = if out.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        raw.lines().skip(1).step_by(2).collect()
    } else {
        raw.to_string()
    };
    (code, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn wait<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The test request of test-approval.py, queued through the real server. Returns (id, B, eph, value).
fn queue_test_request(s: &Server, ks: &Keystore) -> (String, Vec<u8>, p256::SecretKey, String) {
    let value = format!("perch-approval-test-{}", hex(&random_bytes::<6>()));
    let now = now_ms();
    let entry = "test/perch-approval-test";
    let h = json!({"test": true, "entry": entry, "created": now, "expires": now + 3_600_000}).to_string().into_bytes();
    let k: [u8; 32] = random_bytes();
    let n1: [u8; 12] = random_bytes();
    let ct = Aes256Gcm::new_from_slice(&k)
        .unwrap()
        .encrypt(&Nonce::from(n1), Payload { msg: json!({"password": value}).to_string().as_bytes(), aad: &sha(&h) })
        .unwrap();
    let wk = ks.wrap(k);
    let eph = p256::SecretKey::generate();
    let rid = format!("test-{}", hex(&random_bytes::<8>()));
    let b = json!({"v": 1, "kind": "lease", "lease_ms": 12 * 3_600_000, "test": true, "id": rid, "host": "workstation", "worker": "w1",
        "entry": entry, "purpose": "End-to-end test of the fingerprint approval (dummy value, no real password)",
        "created": now, "expires": now + 3_600_000, "eph": b64(eph.public_key().to_public_key_der().unwrap().as_bytes()),
        "blob": {"h": b64(&h), "nonce": b64(&n1), "ct": b64(&ct), "wk": b64(&wk)}})
    .to_string()
    .into_bytes();
    let signer = SigningKey::generate(); // the daemon key, not pinned on the phone
    let (code, a) = api(s, "POST", "/api/approvals", Some(&json!({"b": b64(&b), "sig": sign(&signer, &b)})));
    assert_eq!((code, a["state"].as_str()), (200, Some("open")), "{a}");
    (rid, b, eph, value)
}

#[test]
fn engine_against_rust_server() {
    let s = server();
    let ks = Keystore::new();
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(FakeHost { notifications_enabled: true, ..Default::default() });
    let cfg = Config {
        files_dir: dir.path().join("files"),
        cache_dir: dir.path().join("cache"),
        default_server: s.url.clone(),
        version_code: 31,
        version_name: "0.31 (abc1234)".into(),
        device: "Pixel 9 Pro, Android 16".into(),
    };
    std::fs::create_dir_all(&cfg.files_dir).unwrap();
    std::fs::create_dir_all(&cfg.cache_dir).unwrap();
    let e = Engine::new(cfg, None, host.clone(), Http::default(), perch_android::engine::system_clock());

    // Key hand-over through /api/vault/phone; the server serves the same keys back.
    let plan = e.call("keysPlan", &json!({"ready": false, "canAuth": true}));
    assert_eq!(plan["action"], "create");
    e.call("keysCreated", &json!({"strongbox": false}));
    let line = e.call("keysPost", &ks.keys_json())["line"].as_str().unwrap().to_string();
    assert_eq!(line, format!("Phone key {} · TEE (no StrongBox)", ks.code()), "keysPost against the real server");
    let (code, phone) = api(&s, "GET", "/api/vault/phone", None);
    assert_eq!(code, 200);
    assert_eq!(phone["answer"], b64(&ks.answer_spki()), "{phone}");
    assert_eq!(phone["challenge"], plan["challenge"]);

    // Push: the stream connects and the app reports its build as running.
    e.push_start();
    wait("connected", || e.link().starts_with("connected").then_some(()));
    let installs = wait("install report", || {
        std::fs::read_to_string(s.home.join("app-installs.jsonl")).ok().filter(|t| t.contains("running"))
    });
    assert!(installs.contains("first start"), "{installs}");

    // A queued approval arrives as a notification with an approve action, and the receipt lands.
    let (rid, b, eph, value) = queue_test_request(&s, &ks);
    let n = wait("approval notification", || {
        host.ops("notify").into_iter().find(|n| n["tag"] == format!("a:{rid}").as_str())
    });
    assert_eq!(n["approve"]["id"], rid.as_str(), "{n}");
    wait("notified receipt on the server", || {
        let (_, a) = api(&s, "GET", &format!("/api/approvals/{rid}"), None);
        a.get("notified").filter(|v| !v.is_null()).cloned()
    });

    // Approve in the app with one fingerprint; the server keeps the signed answer.
    let o = open_in_app(&e, &ks, &rid, true);
    assert!(o.prompt.is_some(), "prompt: {}", o.msg);
    assert_eq!(o.msg, "Released test/perch-approval-test to w1 until done (encrypted for its daemon only).");
    let (code, a) = api(&s, "GET", &format!("/api/approvals/{rid}"), None);
    assert_eq!((code, a["state"].as_str()), (200, Some("approved")), "{a}");
    let ans = &a["answer"];
    assert_eq!(ans["by"], "phone");
    let araw = unb64(ans["a"].as_str().unwrap()).unwrap();
    assert!(verify(&ks.answer_spki(), &araw, ans["sig"].as_str().unwrap()), "signed by the phone's answer key");
    let av: Value = serde_json::from_slice(&araw).unwrap();
    assert_eq!((av["id"].as_str(), av["decision"].as_str()), (Some(rid.as_str()), Some("approve")));
    assert_eq!(unb64(av["bh"].as_str().unwrap()).unwrap(), sha(&b).to_vec());
    let got: Value = serde_json::from_str(&open_answer(&eph, &b, &av).unwrap()).unwrap();
    assert_eq!(got["password"], value.as_str(), "the dummy value came back intact");

    // The answered approval closes its notification over the push stream.
    wait("notification closed", || host.ops("cancel").contains(&json!({"tag": format!("a:{rid}")})).then_some(()));
    e.push_stop();
    wait("push loop ended", || (!e.push_running()).then_some(()));
}

//! HTTP API, static files, security, SSE, uploads, push, approvals, background, TLS.
//! Ports `test/web-smoke.ts`, `push.ts`, `files.ts`, `web-bind.ts` behaviour.

mod common;
use common::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn has_security_headers(h: &reqwest::header::HeaderMap) {
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["cross-origin-opener-policy"], "same-origin");
    assert_eq!(h["cross-origin-resource-policy"], "same-origin");
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h["permissions-policy"], "microphone=(self), camera=(), geolocation=()");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn static_ui_and_headers() {
    let s = serve().await;
    let c = client();
    let r = c.get(s.url("/")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    has_security_headers(r.headers());
    assert_eq!(r.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(r.headers()["cache-control"], "no-cache");
    assert!(r.text().await.unwrap().contains("<title>perch</title>"));

    let r = c.get(s.url("/assets/main-1a2b3c4d.js")).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "text/javascript; charset=utf-8");
    assert_eq!(r.headers()["cache-control"], "public, max-age=31536000, immutable");
    assert_eq!(r.headers()["vary"], "Accept-Encoding");
    assert!(r.headers().get("content-encoding").is_none());
    // Precompressed sibling when the client takes gzip; same type and cache; not with q=0.
    let r = c.get(s.url("/assets/main-1a2b3c4d.js")).header("accept-encoding", "br, gzip;q=0.8").send().await.unwrap();
    assert_eq!(r.headers()["content-encoding"], "gzip");
    assert_eq!(r.headers()["content-type"], "text/javascript; charset=utf-8");
    assert_eq!(r.headers()["cache-control"], "public, max-age=31536000, immutable");
    has_security_headers(r.headers());
    let body = r.bytes().await.unwrap();
    let mut plain = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&body[..]), &mut plain).unwrap();
    assert_eq!(plain, "console.log(1)");
    let r = c.get(s.url("/assets/main-1a2b3c4d.js")).header("accept-encoding", "gzip;q=0").send().await.unwrap();
    assert!(r.headers().get("content-encoding").is_none());
    let r = c.get(s.url("/assets/style.css")).header("accept-encoding", "gzip").send().await.unwrap();
    assert!(r.headers().get("content-encoding").is_none(), "no sibling: plain");
    assert_eq!(c.get(s.url("/assets/main-1a2b3c4d.js.gz")).send().await.unwrap().headers()["content-type"], "application/octet-stream");
    let r = c.get(s.url("/assets/perch_ui_bg.0123abcd.wasm")).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "application/wasm");
    let r = c.get(s.url("/assets/style.css")).send().await.unwrap();
    assert_eq!(r.headers()["cache-control"], "public, max-age=300");
    for (p, cache) in [("/sw.js", "no-cache"), ("/manifest.webmanifest", "no-cache"), ("/icon-192.png", "public, max-age=3600"), ("/pcm-worklet.js", "no-cache"), ("/fonts/a.woff2", "public, max-age=31536000, immutable")] {
        let r = c.get(s.url(p)).send().await.unwrap();
        assert_eq!(r.status(), 200, "{p}");
        assert_eq!(r.headers()["cache-control"], cache, "{p}");
        has_security_headers(r.headers());
    }

    // 404s are plain text, with the headers too.
    let r = c.get(s.url("/nope")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    has_security_headers(r.headers());
    assert_eq!(r.text().await.unwrap(), "not found");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_traversal_and_bad_escapes() {
    let s = serve().await;
    write(&s.dir.path().join("secret.txt"), "TOPSECRET");
    for p in [
        "/assets/..%2f..%2fsecret.txt",
        "/assets/%2e%2e/%2e%2e/secret.txt",
        "/assets/..%5c..%5csecret.txt",
        "/fonts/..%2f..%2fsecret.txt",
        "/media/..%2fsettings.json",
        "/files/..%2fsettings.json",
        "/assets/%2fetc%2fpasswd",
    ] {
        let out = raw(s.addr, &format!("GET {p} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"));
        assert!(!out.contains("TOPSECRET") && !out.contains("root:"), "{p}: {out}");
        assert!(out.starts_with("HTTP/1.1 404") || out.starts_with("HTTP/1.1 400"), "{p}: {out}");
    }
    // A symlink inside dist is not followed.
    std::os::unix::fs::symlink(s.dir.path().join("secret.txt"), s.dir.path().join("dist/assets/link.js")).unwrap();
    let out = raw(s.addr, "GET /assets/link.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    assert!(out.starts_with("HTTP/1.1 404"), "{out}");
    // decodeURIComponent errors are a 400, not a crash.
    let out = raw(s.addr, "GET /assets/%E0%A4%A HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    assert!(out.starts_with("HTTP/1.1 400"), "{out}");
    assert!(out.to_ascii_lowercase().contains("x-content-type-options: nosniff"));
    let out = raw(s.addr, "GET /files/%E0%A4%A HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    assert!(out.starts_with("HTTP/1.1 404"), "{out}");
    // The server is still up.
    assert_eq!(client().get(s.url("/")).send().await.unwrap().status(), 200);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_allowlist_and_origin_checks() {
    let s = serve().await;
    let get = |host: &str| raw(s.addr, &format!("GET /api/usage HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"));
    for ok in ["127.0.0.1", "127.0.0.1:4320", "[::1]:4320", "localhost:1", "perch.example", "PERCH.EXAMPLE.", "perch-test.example.ts.net"] {
        assert!(get(ok).starts_with("HTTP/1.1 200"), "{ok}");
    }
    let out = get("evil.example");
    assert!(out.starts_with("HTTP/1.1 421"), "{out}");
    assert!(out.ends_with("unknown host name (PERCH_HOSTNAMES)\n"), "{out}");
    assert!(out.to_ascii_lowercase().contains("x-content-type-options: nosniff"));

    let c = client();
    let r = c.post(s.url("/api/chat")).header("origin", "http://evil.example").json(&json!({"text":"hi"})).send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"cross-origin request refused"}));
    let r = c.post(s.url("/api/chat")).header("sec-fetch-site", "cross-site").json(&json!({"text":"hi"})).send().await.unwrap();
    assert_eq!(r.status(), 403);
    // Same origin passes.
    let r = c.post(s.url("/api/chat")).header("origin", format!("http://{}", s.addr)).json(&json!({"text":"hi"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    // Terminals and speech: own messages.
    let e = Ws::connect(s.addr, "/api/term?session=x", Some("http://evil.example")).err().unwrap();
    assert!(e.starts_with("HTTP/1.1 403") && e.contains("{\"error\":\"cross-origin terminal refused\"}"), "{e}");
    let e = Ws::connect(s.addr, "/api/stt", Some("http://evil.example")).err().unwrap();
    assert!(e.starts_with("HTTP/1.1 403") && e.contains("{\"error\":\"cross-origin speech refused\"}"), "{e}");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn state_snapshot_and_events() {
    let s = serve().await;
    let c = client();
    let r = c.get(s.url("/api/state")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let v: Value = r.json().await.unwrap();
    let snap: perch_types::Snapshot = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(snap.window, 12 * 3_600_000);
    assert_eq!(snap.version.as_deref(), Some("test"));
    assert_eq!(snap.user, "Tester");
    assert!(v.get("uploadMax").is_some() && v.get("bossTmux").is_some());

    // SSE: the first frame at once, another after a change.
    let mut r = c.get(s.url("/api/events")).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    has_security_headers(r.headers());
    let first = String::from_utf8(r.chunk().await.unwrap().unwrap().to_vec()).unwrap();
    assert!(first.starts_with("retry: 2000\nevent: state\ndata: {"), "{first}");
    let body = first.trim_end().split("data: ").nth(1).unwrap();
    serde_json::from_str::<perch_types::Snapshot>(body).unwrap();
    // A chat line changes the fingerprint: a new frame within ~1 s.
    c.post(s.url("/api/chat")).json(&json!({"text":"ping"})).send().await.unwrap();
    let mut got = String::new();
    let t = Instant::now();
    while !got.contains("\"text\":\"ping\"") && t.elapsed() < Duration::from_secs(5) {
        if let Ok(Ok(Some(c))) = tokio::time::timeout(Duration::from_secs(5), r.chunk()).await {
            got.push_str(&String::from_utf8_lossy(&c));
        }
    }
    // Later frames are patches against the frame before (`stream.rs`).
    assert!(got.contains("event: patch\ndata: "), "{got}");
    assert!(got.contains("\"text\":\"ping\""));
    // Gzip when the client takes it; the first frame decodes on its own (sync flush).
    let mut r = c.get(s.url("/api/events")).header("accept-encoding", "gzip").send().await.unwrap();
    assert_eq!(r.headers()["content-encoding"], "gzip");
    let mut wire = Vec::new();
    let mut text = String::new();
    while !text.contains("\n\n") {
        wire.extend_from_slice(&r.chunk().await.unwrap().unwrap());
        text.clear();
        let _ = std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&wire[..]), &mut text);
    }
    assert!(text.starts_with("retry: 2000\nevent: state\ndata: {"), "{text}");
    assert!(text.contains("\"archivedCount\":0"), "{text}");
    // The archive the live stream leaves out.
    let a: Value = c.get(s.url("/api/archive")).send().await.unwrap().json().await.unwrap();
    assert_eq!(a, json!([]));
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chat_answer_tap_settings() {
    let s = serve().await;
    let c = client();
    let post = |p: &str, b: Value| c.post(s.url(p)).json(&b).send();
    let r = post("/api/chat", json!({})).await.unwrap();
    assert_eq!((r.status().as_u16(), r.json::<Value>().await.unwrap()), (400, json!({"error":"empty message"})));
    let r = post("/api/chat", json!({"images":[{"mimeType":"image/bmp","data":"AAAA"}]})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"images must be png, jpg, webp or gif, under 12 MB"}));
    let r = post("/api/chat", json!({"files":["nope"]})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"unknown file: upload it first"}));
    let png = base64_encode(&[0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0]);
    let r = post("/api/chat", json!({"text":"  hello  ","images":[{"mimeType":"image/png","data":png}]})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"ok":true}));
    let chat = std::fs::read_to_string(s.home.join("chat.jsonl")).unwrap();
    let line: Value = serde_json::from_str(chat.lines().last().unwrap()).unwrap();
    assert_eq!(line["text"], "hello");
    assert_eq!(line["from"], "user");
    let img = line["images"][0].as_str().unwrap();
    assert!(s.home.join("media").join(img).is_file());
    // The image is served from /media/.
    let r = c.get(s.url(&format!("/media/{img}"))).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.headers()["content-type"].to_str().unwrap()), (200, "image/png"));
    let inbox: Vec<_> = std::fs::read_dir(s.home.join("agents/boss/inbox")).unwrap().flatten().collect();
    assert_eq!(inbox.len(), 1);
    let m: Value = serde_json::from_str(&std::fs::read_to_string(inbox[0].path()).unwrap()).unwrap();
    assert_eq!(m["kind"], "user");
    assert!(m["text"].as_str().unwrap().starts_with("hello\n[image attached: "));

    // tap: unknown worker
    let r = post("/api/tap", json!({"worker":"ghost"})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"unknown worker"}));

    // answer
    write(&s.home.join("questions/q1.json"), r#"{"id":"q1","ts":1,"worker":"alpha","question":"Which?"}"#);
    let r = post("/api/answer", json!({"id":"q2","text":"x"})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"no open question with that id"}));
    let r = post("/api/answer", json!({"id":"q1","text":"  "})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"empty answer"}));
    let r = post("/api/answer", json!({"id":"q1","text":" B "})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"ok":true}));
    let q: Value = serde_json::from_str(&std::fs::read_to_string(s.home.join("questions/q1.json")).unwrap()).unwrap();
    assert_eq!((q["answered"]["text"].as_str(), q["answered"]["how"].as_str()), (Some("B"), Some("button")));
    let r = post("/api/answer", json!({"id":"q1","text":"again"})).await.unwrap();
    assert_eq!(r.status(), 400);

    // settings
    let r = c.get(s.url("/api/settings")).send().await.unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["settings"]["userName"], "Tester");
    assert!(v["hostname"].as_str().is_some_and(|h| !h.is_empty()));
    assert_eq!(v["models"][0]["id"], "anthropic/claude");
    let r = post("/api/settings", json!({"settings":{"workerModels":[{"model":"nope","thinking":""}]}})).await.unwrap();
    assert_eq!(r.status(), 400);
    let r = post("/api/settings", json!({"settings":{"userName":"[x]"}})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"name: at most 40 characters, no brackets"}));
    let r = post("/api/settings", json!({"settings":{"userName":" Alice ","memoryMax":"24G","startDir":"/tmp","boss":{"model":"a/b"},"stt":{"keepAudio":false},"bogus":1,
        "workerModels":[{"model":"a/b","thinking":"high","note":"  line \r\n two\t \n"}]}})).await.unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["settings"]["userName"], "Alice");
    assert_eq!(v["settings"]["boss"]["model"], "a/b");
    assert_eq!(v["settings"]["workerModels"][0]["note"], "line\n two");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(s.home.join("settings.json")).unwrap()).unwrap();
    assert!(saved.get("bogus").is_none());
    assert!(saved.get("memoryMax").is_none());
    assert!(saved.get("startDir").is_none());
    assert_ne!(saved["stt"]["keepAudio"], false);

    // agent brief
    let r = c.get(s.url("/api/agent?name=Bad!")).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"bad name"}));
    write(&s.home.join("agents/alpha/brief.md"), "do it");
    let r = c.get(s.url("/api/agent?name=alpha")).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"brief":"do it"}));
    // history of a session that does not exist
    let r = c.get(s.url("/api/history?session=__x")).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"no such session"}));
    // resume / recover / adopt validation
    let r = post("/api/resume", json!({"name":"Bad"})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"unknown agent"}));
    let r = post("/api/recover", json!({"target":"alpha","model":"x/y"})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"Choose an available recovery model"}));
    let r = post("/api/adopt", json!({"name":"boss"})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"name: lowercase letters, digits and dashes"}));
    let r = post("/api/adopt", json!({"name":"new-one","pid":1})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"that pi session is gone or was already adopted"}));
    let r = post("/api/adopt", json!({"name":"new-one","session":"nope"})).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"no such tmux session"}));
    // node.sh only over HTTPS
    let r = c.get(s.url("/node.sh")).send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert!(r.text().await.unwrap().starts_with("node.sh is only served over HTTPS: "));
    s.stop().await;
}

fn base64_encode(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_and_download() {
    let s = serve_with(|_, cfg, _| cfg.upload_max = 1000).await;
    let c = client();
    let r = c.post(s.url("/api/upload?name=Notes%20f%C3%BCr%20Alice.md")).body("hello file").send().await.unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["size"], 10);
    let name = v["name"].as_str().unwrap().to_string();
    let path = s.home.join("files").join(&name);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let r = c.get(s.url(&format!("/files/{name}"))).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/octet-stream");
    assert_eq!(r.headers()["content-security-policy"], "default-src 'none'; sandbox");
    let cd = r.headers()["content-disposition"].to_str().unwrap().to_string();
    assert_eq!(cd, "attachment; filename=\"Notes_f_r_Alice.md\"; filename*=UTF-8''Notes_f%C3%BCr_Alice.md");
    assert_eq!(r.text().await.unwrap(), "hello file");
    // limits
    let r = c.post(s.url("/api/upload?name=big.bin")).body(vec![0u8; 2000]).send().await.unwrap();
    assert_eq!(r.status(), 413);
    assert!(r.json::<Value>().await.unwrap()["error"].as_str().unwrap().starts_with("files must be under "));
    let r = c.post(s.url("/api/upload?name=e.txt")).body("").send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"empty file"}));
    let r = c.post(s.url("/api/upload")).body("x").send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"name: the file's name"}));
    // nothing half-written stays behind
    assert_eq!(std::fs::read_dir(s.home.join("files")).unwrap().count(), 1);
    // a chat with the file
    let r = c.post(s.url("/api/chat")).json(&json!({"files":[name]})).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"ok":true}));
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn push_stream() {
    isolate();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    seed_home(&home);
    let now = perch_core::fs_util::now_ms();
    write(&home.join("notify.jsonl"), format!("{}\n{}\n{}\n",
        json!({"id":1,"at":now - 25 * 3_600_000,"kind":"boss","tag":"old","title":"t","body":"b"}),
        json!({"id":2,"at":now,"kind":"boss","tag":"a","title":"t","body":"b"}),
        json!({"id":3,"at":now,"kind":"boss","tag":"b","title":"t","body":"b"})));
    write(&home.join("app-dist/version.json"), r#"{"versionCode":7,"versionName":"1.7"}"#);
    let mut cfg = config(&home);
    cfg.push_heartbeat = Duration::from_millis(300);
    let opts = perch_web::WebOptions { home: home.clone(), dist: make_dist(dir.path()), listen: vec!["127.0.0.1:0".parse().unwrap()], tls: None, hostnames: vec![] };
    let running = perch_web::start(opts, cfg).await.unwrap();
    let base = format!("http://{}", running.addrs[0]);
    // Older than 24 h: dropped from the file at load.
    assert_eq!(std::fs::read_to_string(home.join("notify.jsonl")).unwrap().lines().count(), 2);
    let c = client();
    let mut r = c.get(format!("{base}/api/push")).header("last-event-id", "2").header("x-perch-app", "7;1.7;Pixel 8").send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    has_security_headers(r.headers());
    let mut got = String::new();
    while !got.contains(": hb") {
        let c = tokio::time::timeout(Duration::from_secs(5), r.chunk()).await.unwrap().unwrap().unwrap();
        got.push_str(&String::from_utf8_lossy(&c));
    }
    assert!(got.starts_with("retry: 5000\nevent: hello\ndata: {\"last\":3}\n\n"), "{got}");
    assert!(got.contains("id: 3\nevent: notify\ndata: {\"id\":3,"), "{got}");
    assert!(!got.contains("id: 2\n"), "{got}");
    // The app shows on the dashboard while connected.
    let st: Value = c.get(format!("{base}/api/state")).send().await.unwrap().json().await.unwrap();
    assert_eq!(st["apps"][0]["device"], "Pixel 8");
    assert_eq!(st["apps"][0]["connected"], 1);
    assert_eq!(st["apps"][0]["latest"], 7);
    // An app install step.
    let resp = c.post(format!("{base}/api/app/install")).json(&json!({"step":"bogus"})).send().await.unwrap();
    assert_eq!(resp.json::<Value>().await.unwrap(), json!({"error":"unknown step"}));
    let resp = c.post(format!("{base}/api/app/install")).json(&json!({"step":"committed","device":"Pixel 8","code":7,"version":"1.7","to":"1.8","how":"auto"})).send().await.unwrap();
    assert_eq!(resp.json::<Value>().await.unwrap(), json!({"ok":true}));
    assert!(std::fs::read_to_string(home.join("app-installs.jsonl")).unwrap().contains("\"step\":\"committed\""));
    // /app/version and the apk
    let v: Value = c.get(format!("{base}/app/version")).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["versionCode"], 7);
    let resp = c.get(format!("{base}/app/perch.apk")).send().await.unwrap();
    assert_eq!(resp.status(), 404);
    has_security_headers(resp.headers());
    drop(r);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let apps: Value = serde_json::from_str(&std::fs::read_to_string(home.join("apps.json")).unwrap()).unwrap();
    assert_eq!(apps["Pixel 8"]["connected"], 0);
    assert_eq!(apps["Pixel 8"]["update"]["to"], "1.8");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approvals_long_poll_and_vault() {
    let s = serve().await;
    let c = client();
    let v: Value = c.get(s.url("/api/approvals")).send().await.unwrap().json().await.unwrap();
    assert_eq!(v, json!({"approvals":[]}));
    let t = Instant::now();
    let r = c.get(s.url("/api/approvals/nope?wait=1")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"no such request"}));
    assert!(t.elapsed() < Duration::from_secs(5));
    let r = c.post(s.url("/api/approvals")).json(&json!({})).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let r = c.post(s.url("/api/approvals/x/bogus")).json(&json!({})).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "not found");
    let r = c.delete(s.url("/api/approvals/x")).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"not found"}));
    let v: Value = c.get(s.url("/api/leases")).send().await.unwrap().json().await.unwrap();
    assert_eq!(v, json!({"leases":[]}));
    let r = c.get(s.url("/api/vault/phone")).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.json::<Value>().await.unwrap()), (404, json!({"error":"no phone keys yet"})));
    let r = c.get(s.url("/api/vault/trust")).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"not enrolled yet"}));
    let v: Value = c.get(s.url("/api/usage")).send().await.unwrap().json().await.unwrap();
    assert!(v["usage"].is_array());
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reviews_routes() {
    let s = serve().await;
    let c = client();
    let r = c.post(s.url("/api/reviews/comment")).json(&json!({"id":"x","index":0,"text":"hi"})).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"Invalid review file."}));
    let id = "0123456789abcdef0123456789abcdef";
    let r = c.post(s.url("/api/reviews/comment")).json(&json!({"id":id,"index":0,"text":"  "})).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"error":"Enter a comment of 1–4000 characters."}));
    // Media: cross-site refused; missing: 404 with the sandbox headers.
    let r = c.get(s.url(&format!("/api/reviews/{id}/0"))).header("sec-fetch-site", "cross-site").send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.json::<Value>().await.unwrap()), (403, json!({"error":"cross-origin media refused"})));
    let r = c.get(s.url(&format!("/api/reviews/{id}/0"))).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.headers()["content-security-policy"], "sandbox; default-src 'none'");
    assert_eq!(r.headers()["cache-control"], "private, no-store");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_work_in_snapshot() {
    // Units as systemd keeps them: `invocation:<unit>` is a symlink to the invocation id, which
    // dangles (live, `exists()` on it hid every job until 25 Nov).
    let s = serve_with(|dir, cfg, _| cfg.job_units = Some(dir.join("units"))).await;
    let units = s.dir.path().join("units");
    std::fs::create_dir_all(&units).unwrap();
    for u in ["job-alpha-route.service", "job-beta-train.service", "job-delta-remote.service"] {
        std::os::unix::fs::symlink("0123456789abcdef0123456789abcdef", units.join(format!("invocation:{u}"))).unwrap();
    }
    let me = std::process::id();
    let now = perch_core::fs_util::now_ms();
    for n in ["alpha", "beta", "gamma"] {
        std::fs::create_dir_all(s.home.join(format!("agents/{n}/session"))).unwrap();
        write(&s.home.join(format!("agents/{n}/status.json")), json!({"name":n,"role":"worker","state":"idle","started":now,"updated":now,"heartbeat":now,"pid":me}).to_string());
    }
    for n in ["delta", "epsilon"] {
        write(&s.home.join(format!("agents/{n}/status.json")), json!({"name":n,"role":"worker","node":"laptop","state":"idle","started":now,"updated":now,"heartbeat":now,"pid":0}).to_string());
    }
    let sess = s.home.join("agents/alpha/session");
    write(&s.home.join("runs/r1/status.json"), json!({"runId":"r1","state":"running","pid":me,"sessionId":format!("{}/x.jsonl", sess.display())}).to_string());
    let t = now / 1000 - 4020;
    write(&s.home.join("jobs/alpha-route/meta"), format!("name=route\nagent=alpha\nunit=job-alpha-route.service\ngpu=0\nqueued={t}\nstate=running\nstarted={t}\n"));
    write(&s.home.join("jobs/beta-train/meta"), format!("name=train\nagent=beta\nunit=job-beta-train.service\ngpu=1\nvram=8000\nqueued={t}\nstate=queued\n"));
    write(&s.home.join("jobs/delta-remote/meta"), format!("name=remote\nagent=delta\nunit=job-delta-remote.service\ngpu=0\nqueued={t}\nstate=running\nstarted={t}\n"));
    // gamma's job says running, but its unit is gone: not counted
    write(&s.home.join("jobs/gamma-old/meta"), "name=old\nagent=gamma\nunit=job-gamma-old.service\nstate=running\nstarted=1\n");
    let v: Value = client().get(s.url("/api/state")).send().await.unwrap().json().await.unwrap();
    let bg = |n: &str| v["workers"].as_array().unwrap().iter().find(|w| w["name"] == n).unwrap()["background"].clone();
    let since = t * 1000;
    assert_eq!(bg("alpha"), json!({"subagents":1,"jobs":1,"queuedJobs":0,"jobList":[{"name":"route","since":since}]}));
    assert_eq!(bg("beta"), json!({"subagents":0,"jobs":0,"queuedJobs":1,"jobList":[{"name":"train","queued":true,"gpu":true,"since":since}]}));
    assert_eq!(bg("gamma"), json!({"subagents":0,"jobs":0,"queuedJobs":0}));
    assert_eq!(bg("delta"), json!({"subagents":0,"jobs":1,"queuedJobs":0,"jobList":[{"name":"remote","since":since}]}));
    assert_eq!(bg("epsilon"), Value::Null);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preflight_fails_fast_without_dist() {
    isolate();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    seed_home(&home);
    let opts = perch_web::WebOptions { home: home.clone(), dist: dir.path().join("no-dist"), listen: vec!["127.0.0.1:0".parse().unwrap()], tls: None, hostnames: vec![] };
    let t = Instant::now();
    let e = perch_web::start(opts, config(&home)).await.err().unwrap().to_string();
    assert!(e.contains("no UI bundle at") && e.contains("index.html missing"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_ends_streams() {
    let s = serve().await;
    let mut r = client().get(s.url("/api/events")).send().await.unwrap();
    r.chunk().await.unwrap().unwrap();
    let addr = s.addr;
    s.stop().await;
    let end = tokio::time::timeout(Duration::from_secs(6), async {
        while let Ok(Some(_)) = r.chunk().await {}
    })
    .await;
    assert!(end.is_ok(), "stream still open after shutdown");
    // No longer accepting.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(client().get(format!("http://{addr}/")).send().await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn https_and_http_on_one_port() {
    isolate();
    let dir = tempfile::tempdir().unwrap();
    let Some((crt, key)) = self_signed(dir.path(), "perch-test.example.ts.net", 90) else {
        eprintln!("SKIP: no openssl");
        return;
    };
    let pem = std::fs::read(&crt).unwrap();
    let until = perch_web::cert_not_after(&pem).unwrap();
    let now = perch_core::fs_util::now_ms();
    assert!(until > now + 85 * 86_400_000 && until < now + 95 * 86_400_000);
    let s = serve_with(|_, _, o| o.tls = Some(tls_opts(crt.clone(), key.clone()))).await;
    let tls_addr = s.running.as_ref().unwrap().addrs[1];
    let c = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .resolve("perch-test.example.ts.net", tls_addr)
        .build()
        .unwrap();
    let r = c.get(format!("https://perch-test.example.ts.net:{}/api/usage", tls_addr.port())).send().await.unwrap();
    assert_eq!(r.status(), 200);
    has_security_headers(r.headers());
    // node.sh over HTTPS: served (the template may be missing in a test checkout: then 500, not 403).
    let r = c.get(format!("https://perch-test.example.ts.net:{}/node.sh", tls_addr.port())).send().await.unwrap();
    assert_ne!(r.status(), 403);
    // Plain HTTP on the same port.
    let r = client().get(format!("http://{tls_addr}/api/usage")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    // The snapshot names the HTTPS address.
    let v: Value = client().get(format!("http://{tls_addr}/api/state")).send().await.unwrap().json().await.unwrap();
    assert!(v["secureUrl"].as_str().unwrap().starts_with("https://perch-test.example.ts.net:"), "{}", v["secureUrl"]);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remaining_small_routes() {
    let s = serve().await;
    let c = client();
    // /index.html is the page too.
    let r = c.get(s.url("/index.html")).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.headers()["cache-control"].to_str().unwrap()), (200, "no-cache"));
    // Vault blobs.
    let r = c.get(s.url("/api/vault/blob?path=Agents/x")).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.json::<Value>().await.unwrap()), (404, json!({"error":"no blob for this entry (export at the laptop)"})));
    let r = c.post(s.url("/api/vault/blobs")).json(&json!({"nope":1})).send().await.unwrap();
    assert_eq!(r.status(), 400);
    has_security_headers(r.headers());
    // A malformed JSON body: 400, not a crash.
    let r = c.post(s.url("/api/vault/blobs")).body("{").send().await.unwrap();
    assert_eq!(r.status(), 400);
    // Usage refresh: offline readings, same shape.
    let v: Value = c.post(s.url("/api/usage/refresh")).send().await.unwrap().json().await.unwrap();
    assert!(v["usage"].is_array());
    // Reviews: reviewed without a valid id.
    let r = c.post(s.url("/api/reviews/reviewed")).json(&json!({"id":"x","index":0})).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.json::<Value>().await.unwrap()), (400, json!({"error":"Invalid review file."})));
    // As in TS: marking a file reviewed needs no pending snapshot.
    let r = c.post(s.url("/api/reviews/reviewed")).json(&json!({"id":"0123456789abcdef0123456789abcdef","index":0})).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"ok":true}));
    // Wrong method on a known path: the 404 text.
    let r = c.delete(s.url("/api/state")).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.text().await.unwrap()), (404, "not found".to_string()));
    s.stop().await;
}

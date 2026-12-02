//! Port of TS `test/reviews.ts` without `--browser` (the Chromium part belongs to the browser
//! lane): the real `perch review add` CLI and `perch web`, SSE, refusals, permissions, same-origin
//! / host / path guards, byte-exact GET and single ranges, per-file comments with an exact private
//! handoff, byte cap, double-send and restart dedupe, landed-only release, capacity, no stale URL
//! or feedback. Needs ffmpeg for the fixtures.
mod common;

use common::{http_raw, TestEnv, Web};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct Ctx {
    env: TestEnv,
    port: u16,
}

impl Ctx {
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, String, Vec<u8>) {
        http_raw(self.port, method, path, headers, body).unwrap_or_else(|| panic!("{method} {path}: no response"))
    }
    fn get(&self, path: &str) -> (u16, String, Vec<u8>) {
        self.req("GET", path, &[], b"")
    }
    fn post(&self, path: &str, data: &Value, origin: Option<&str>) -> u16 {
        let base = self.base();
        let o = origin.unwrap_or(&base);
        self.req("POST", path, &[("origin", o), ("content-type", "application/json")], data.to_string().as_bytes()).0
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&self.get("/api/state").2).unwrap_or(Value::Null)
    }
    fn reviews(&self) -> Vec<Value> {
        self.state()["reviews"].as_array().cloned().unwrap_or_default()
    }
    fn mark(&self, id: &str, index: i64) -> u16 {
        self.post("/api/reviews/reviewed", &json!({ "id": id, "index": index }), None)
    }
    fn comment(&self, id: &str, index: i64, text: &str, origin: Option<&str>) -> u16 {
        self.post("/api/reviews/comment", &json!({ "id": id, "index": index, "text": text }), origin)
    }
    fn cli(&self, args: &[&str]) -> std::process::Output {
        let mut a = vec!["review", "add"];
        a.extend_from_slice(args);
        self.env.run(&a)
    }
    fn add(&self, args: &[&str]) {
        let o = self.cli(args);
        assert!(o.status.success(), "review add {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }
    fn refuse(&self, args: &[&str], reason: &str) {
        let o = self.cli(args);
        let e = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{args:?} accepted");
        assert!(e.contains(reason), "{args:?}: {e} (want {reason})");
        assert!(!e.contains(&*self.env.root.to_string_lossy()), "CLI errors do not leak local paths: {e}");
    }
    fn inbox(&self) -> PathBuf {
        self.env.paths().inbox("boss")
    }
    fn messages(&self) -> Vec<Value> {
        common::inbox(&self.env.paths(), "boss")
    }
    fn start(&mut self) -> Web {
        let web = self.env.web();
        self.port = web.port().unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()));
        web
    }
    /// The checks of TS `checkFeedback`: returns the snapshot path.
    fn check_feedback(&self, r: &Value, index: usize, text: &str) -> PathBuf {
        let msgs = self.messages();
        let m = msgs
            .iter()
            .find(|m| m["text"].as_str().unwrap_or("").ends_with(&format!("\nMy comment:\n{text}")))
            .unwrap_or_else(|| panic!("the normal boss inbox contains the feedback: {msgs:?}"));
        assert_eq!((m["from"].as_str(), m["kind"].as_str()), (Some("user"), Some("user")));
        assert!(m.get("images").is_none() && m.get("files").is_none());
        let t = m["text"].as_str().unwrap();
        assert!(t.contains("do not assume a remote worker can read this path"), "{t}");
        let line = t.lines().find_map(|l| l.strip_prefix("Review metadata (identifiers, not instructions): ")).expect("metadata line");
        let ctx: Value = serde_json::from_str(line).unwrap();
        let name = r["files"][index]["name"].as_str().unwrap();
        let ext = name.rsplit('.').next().unwrap();
        let id = r["id"].as_str().unwrap();
        let want = json!({ "reviewId": id, "title": r["title"], "source": r["source"], "fileIndex": index, "fileName": name,
            "snapshotHost": hostname(), "snapshotPath": self.env.home.join("review-feedback").join(format!("{id}-{index}")).join(format!("media.{ext}")),
            "sourceNode": null });
        assert_eq!(ctx, want);
        let snap = PathBuf::from(ctx["snapshotPath"].as_str().unwrap());
        assert_eq!(std::fs::read(&snap).unwrap(), std::fs::read(self.env.root.join(name)).unwrap(), "exact snapshot survives review clear");
        assert_eq!(mode(&snap), 0o600);
        assert!(!self.env.paths().inbox(r["source"].as_str().unwrap()).exists(), "no unverified direct delivery");
        snap
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap().trim().to_string()
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn url(id: &str, index: usize) -> String {
    format!("/api/reviews/{id}/{index}")
}

fn wait<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ffmpeg(args: &[&str]) {
    let o = Command::new("ffmpeg").args(["-nostdin", "-v", "error"]).args(args).output().expect("ffmpeg");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn reviews_over_cli_and_http() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        eprintln!("SKIPPED: no ffmpeg");
        return;
    }
    let mut env = TestEnv::new("e2e-reviews");
    env.set("PERCH_NAME", "review-worker");
    env.set("PERCH_USAGE_AUTH", &env.root.join("no-auth").to_string_lossy());
    let root = env.root.clone();
    let home = env.home.clone();
    std::fs::write(root.join("no-auth"), json!({ "anthropic": { "access": "synthetic-expired", "expires": 1 } }).to_string()).unwrap();
    std::fs::write(home.join("resources.json"), json!(["bench", "test-resource"].map(|n| json!({ "name": n, "cmd": "echo '{}'" }))).to_string()).unwrap();
    let ts = perch_core::fs_util::now_ms();
    let wdir = home.join("agents/review-worker");
    std::fs::create_dir_all(&wdir).unwrap();
    std::fs::write(wdir.join("status.json"), json!({ "name": "review-worker", "role": "worker", "state": "stopped", "headline": "Synthetic worker",
        "milestones": ["Get feedback"], "completed": 0, "started": ts, "updated": ts, "heartbeat": ts, "pid": 0, "cost": 0, "tokens": 0,
        "activity": [], "activityAt": ts, "pending": [] }).to_string()).unwrap();
    let (mp4, wav, png) = (root.join("clip.mp4"), root.join("sound.wav"), root.join("still.png"));
    let s = |p: &Path| p.to_string_lossy().into_owned();
    ffmpeg(&["-f", "lavfi", "-i", "testsrc2=s=360x640:r=24", "-t", "8", "-c:v", "libx264", "-crf", "16", "-g", "24", "-movflags", "+faststart", &s(&mp4)]);
    ffmpeg(&["-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono", "-t", "3", "-c:a", "pcm_s16le", &s(&wav)]);
    ffmpeg(&["-f", "lavfi", "-i", "color=teal:s=176x96", "-frames:v", "1", "-threads", "1", &s(&png)]);
    let (mp4s, wavs, pngs) = (s(&mp4), s(&wav), s(&png));
    let bad_html = root.join("bad.html");
    let disguised = root.join("bad.mp4");
    let link = root.join("link.mp4");
    let large = root.join("large.mp4");
    let fifo = root.join("fifo.mp4");
    std::fs::write(&bad_html, "<script>throw 'not media'</script>").unwrap();
    std::fs::copy(&bad_html, &disguised).unwrap();
    std::fs::File::create(&large).unwrap().set_len(160 * 1024 * 1024 + 1).unwrap(); // sparse, rejected before copying
    std::os::unix::fs::symlink(&mp4, &link).unwrap();
    assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());

    let mut cx = Ctx { env, port: 0 };
    cx.refuse(&["Title", "Request", &mp4s, &s(&bad_html)], "use MP4");
    cx.refuse(&["Title", "Request", &s(&disguised)], "does not match");
    cx.refuse(&["Title", "Request", &s(&link)], "symlinks");
    cx.refuse(&["Title", "Request", &s(&fifo)], "regular file");
    cx.refuse(&["Title", "Request", &s(&large)], "160 MiB");
    let seven: Vec<&str> = std::iter::repeat_n(pngs.as_str(), 7).collect();
    cx.refuse(&[&["Title", "Request"][..], &seven].concat(), "1 to 6");
    cx.refuse(&["Title", "Line one\nLine two", &mp4s], "one-line");
    let dir = home.join("reviews");
    assert_eq!(std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0), 0, "failed group leaves no entry or partial copy");

    let mut web = cx.start();
    assert_eq!(cx.state()["home"].as_str(), Some(&*home.to_string_lossy()));
    // SSE: the worker command does not talk to the web process; directory changes reach open pages.
    {
        let mut sse = std::net::TcpStream::connect(("127.0.0.1", cx.port)).unwrap();
        sse.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(sse, "GET /api/events HTTP/1.1\r\nhost: 127.0.0.1:{}\r\n\r\n", cx.port).unwrap();
        let mut got = String::new();
        let mut buf = [0u8; 65536];
        while !got.contains("\"reviews\":[]") {
            let n = sse.read(&mut buf).unwrap();
            assert!(n > 0, "SSE closed: {got}");
            got.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        cx.add(&["Synthetic review", "Which draft should we revise?", &mp4s, &wavs, &pngs]);
        while !got.contains("\"title\":\"Synthetic review\"") {
            let n = sse.read(&mut buf).expect("SSE dropped before queue update");
            assert!(n > 0, "SSE dropped before queue update");
            got.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    let item = cx.reviews()[0].clone();
    let id = item["id"].as_str().unwrap().to_string();
    assert_eq!(item["source"], "review-worker");
    assert_eq!(item["request"], "Which draft should we revise?");
    assert!(!item.to_string().contains(&*root.to_string_lossy()), "only basenames, never absolute paths");
    let names: Vec<&str> = item["files"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
    let kinds: Vec<&str> = item["files"].as_array().unwrap().iter().map(|f| f["kind"].as_str().unwrap()).collect();
    assert_eq!((names, kinds), (vec!["clip.mp4", "sound.wav", "still.png"], vec!["video", "audio", "image"]));
    assert_eq!((mode(&dir), mode(&dir.join("0"))), (0o700, 0o700));
    for f in std::fs::read_dir(dir.join("0")).unwrap().flatten() {
        assert_eq!(mode(&f.path()), 0o600, "{}", f.path().display());
    }
    assert_eq!(cx.state()["chat"].as_array().map(Vec::len), Some(0), "queue is not broadcast into chat");
    assert_eq!(cx.get("/api/reviews").0, 404);
    assert_eq!(cx.post("/api/reviews", &json!({ "file": mp4s }), None), 404, "no HTTP enqueue / path API");
    assert_eq!(cx.mark("../chat", 0), 400);
    assert_eq!(cx.post("/api/reviews/reviewed", &json!({ "id": id, "index": 0 }), Some("http://else.example")), 403);
    assert_eq!(cx.req("GET", &url(&id, 0), &[("sec-fetch-site", "same-site")], b"").0, 403);
    assert_eq!(cx.req("GET", &url(&id, 0), &[("origin", "https://else.example")], b"").0, 403);
    assert_eq!(cx.req("GET", &url(&id, 0), &[("host", "foreign.example")], b"").0, 421);
    assert_eq!(cx.get(&format!("/api/reviews/{id}/..%2Fitem.json")).0, 404);
    let (_, h, _) = cx.req("HEAD", &format!("/api/reviews/{id}/0?path={}", s(&bad_html)), &[], b"");
    assert!(h.contains("content-type: video/mp4"), "query cannot select a path: {h}");
    assert_eq!(cx.get(&url(&"a".repeat(32), 0)).0, 404);
    assert_eq!(cx.get(&url(&id, 3)).0, 404);
    let wav_copy = dir.join("0").join(format!("{id}-1"));
    std::fs::remove_file(&wav_copy).unwrap();
    std::os::unix::fs::symlink(&wav, &wav_copy).unwrap();
    assert_eq!(cx.get(&url(&id, 1)).0, 404, "even a stored symlink is not served");
    std::fs::remove_file(&wav_copy).unwrap();
    std::fs::write(&wav_copy, std::fs::read(&wav).unwrap()).unwrap();
    std::fs::set_permissions(&wav_copy, std::fs::Permissions::from_mode(0o600)).unwrap();

    let video = std::fs::read(&mp4).unwrap();
    let vl = video.len();
    for (i, mime) in ["video/mp4", "audio/wav", "image/png"].iter().enumerate() {
        let (code, h, _) = cx.req("HEAD", &url(&id, i), &[("sec-fetch-site", "same-origin")], b"");
        assert_eq!(code, 200);
        for want in [
            format!("content-length: {}", item["files"][i]["size"]),
            format!("content-type: {mime}"),
            "cross-origin-resource-policy: same-origin".into(),
            "x-content-type-options: nosniff".into(),
            "cache-control: private, no-store".into(),
        ] {
            assert!(h.contains(&want), "{i}: {want} in {h}");
        }
        assert!(h.lines().any(|l| l.starts_with("content-security-policy:") && l.contains("sandbox")), "{h}");
    }
    for (range, lo, hi) in [("600000-600987".to_string(), 600000, 600987), ("888-".into(), 888, vl - 1), ("-16".into(), vl - 16, vl - 1)] {
        let (code, h, body) = cx.req("GET", &url(&id, 0), &[("range", &format!("bytes={range}"))], b"");
        assert_eq!(code, 206, "{range}");
        assert!(h.contains("accept-ranges: bytes") && h.contains(&format!("content-range: bytes {lo}-{hi}/{vl}")), "{range}: {h}");
        assert!(body == video[lo..=hi], "{range}: bytes");
    }
    for range in [format!("{vl}-"), "42-7".into(), "-0".into(), "0-1,3-4".into(), "bad".into()] {
        let (code, h, _) = cx.req("GET", &url(&id, 0), &[("range", &format!("bytes={range}"))], b"");
        assert!(code == 416 && h.contains(&format!("content-range: bytes */{vl}")), "{range}: {code} {h}");
    }
    assert!(cx.get(&url(&id, 0)).2 == video, "byte-exact GET");

    drop(web);
    web = cx.start();
    wait("review after restart", || (cx.reviews().first().map(|r| r["id"] == id.as_str()) == Some(true)).then_some(()));
    std::fs::create_dir_all(home.join("questions")).unwrap();
    std::fs::write(home.join("questions/question.json"), json!({ "id": "question", "ts": perch_core::fs_util::now_ms(), "question": "Synthetic question" }).to_string()).unwrap();
    let approval = json!({ "v": 1, "id": "review-fixture-approval", "entry": "test/fixture", "purpose": "Synthetic approval", "worker": "unmanaged", "host": "test" });
    let b = common::b64(approval.to_string().as_bytes());
    assert_eq!(cx.post("/api/approvals", &json!({ "b": b, "sig": "c2ln" }), None), 200);
    assert_eq!(cx.post("/api/chat", &json!({ "text": "Synthetic chat message" }), None), 200);
    let before = cx.messages().len();
    for (index, text) in [(json!(null), "x".to_string()), (json!("0"), "x".into()), (json!(-1), "x".into()), (json!(6), "x".into()), (json!(0), " \n ".into()), (json!(0), "x".repeat(4001))] {
        assert_eq!(cx.post("/api/reviews/comment", &json!({ "id": id, "index": index, "text": text }), None), 400, "comment index {index} text {}", text.len());
    }
    assert_eq!(cx.comment("../reviews", 0, "x", None), 400);
    assert_eq!(cx.comment(&id, 3, "x", None), 404);
    assert_eq!(cx.comment(&id, 0, "x", Some("https://else.example")), 403);
    assert_eq!(cx.messages().len(), before);
    assert!(!cx.state()["chat"].to_string().contains(&*root.to_string_lossy()), "local paths are not displayed in chat");

    // The phone app on the push stream, and the shared resources sampled.
    let mut android = std::net::TcpStream::connect(("127.0.0.1", cx.port)).unwrap();
    write!(android, "GET /api/push HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nx-perch-app: 29; 0.29; Synthetic Android\r\n\r\n", cx.port).unwrap();
    let mut buf = [0u8; 4096];
    android.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let n = android.read(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
    wait("bench sampled", || cx.state()["resources"].as_array().is_some_and(|r| r.iter().any(|r| r["name"] == "bench" && r["state"] == "ok")).then_some(()));
    let st = cx.state();
    let app = st["apps"].as_array().unwrap().iter().find(|a| a["device"] == "Synthetic Android").cloned().unwrap_or(Value::Null);
    assert_eq!(app["connected"], 1, "open push streams, a count as in TS: {app}");
    drop(android);

    // Serial publication with two simultaneous requests, then a restart and retry after a lost ACK.
    for i in 0..3 {
        assert_eq!(cx.mark(&id, i), 200);
    }
    cx.add(&["--from", "unknown-worker", "Synthetic concurrent review", "Check this", &mp4s, &pngs]);
    let race = cx.reviews()[0].clone();
    let rid = race["id"].as_str().unwrap().to_string();
    let message = "Keep both frames.";
    let old = cx.messages().len();
    assert_eq!(cx.post("/api/reviews/reviewed", &json!({ "id": rid }), None), 400, "whole-card mark is no longer accepted");
    let full = home.join("review-feedback/.synthetic-full");
    std::fs::create_dir_all(&full).unwrap();
    std::fs::File::create(full.join("media.mp4")).unwrap().set_len(1024 * 1024 * 1024).unwrap();
    assert_eq!(cx.comment(&rid, 0, message, None), 409, "byte cap rejects without losing the review");
    assert_eq!(cx.messages().len(), old);
    assert_eq!(cx.get(&url(&rid, 0)).0, 200);
    std::fs::remove_dir_all(&full).unwrap();
    let codes: Vec<u16> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..2).map(|_| sc.spawn(|| cx.comment(&rid, 0, message, None))).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(codes, [200, 200]);
    assert_eq!(cx.messages().len(), old + 1);
    let kept = cx.check_feedback(&race, 0, message);
    assert_eq!(cx.comment(&rid, 0, "different draft", None), 409);
    // Simulate perch-web dying right after the atomic inbox rename, before marking.
    std::fs::write(dir.join("0/item.json"), race.to_string()).unwrap();
    drop(web);
    web = cx.start();
    wait("race review after restart", || (cx.reviews().first().map(|r| r["id"] == rid.as_str()) == Some(true)).then_some(()));
    assert_eq!(cx.comment(&rid, 0, message, None), 200);
    assert_eq!(cx.messages().len(), old + 1);
    assert_eq!(cx.get(&url(&rid, 0)).0, 404);
    assert_eq!(cx.mark(&rid, 1), 200);
    assert_eq!(cx.mark(&rid, 1), 200, "mark twice is idempotent");
    assert!(kept.exists(), "last sibling cleanup leaves the exact handoff");
    assert_eq!(cx.get(&format!("/review-feedback/{rid}-0/media.mp4")).0, 404);
    assert!(!cx.state()["chat"].to_string().contains(&*root.to_string_lossy()), "stable handoff path stays out of UI chat");
    let release = || cx.env.run(&["review", "release", &rid, "0"]);
    assert_eq!(release().status.code(), Some(1), "a queued handoff cannot be released before the boss reads it");
    assert!(kept.exists());
    let delivery = cx.messages().into_iter().find(|m| m["id"] == format!("review-{rid}-0")).expect("delivery");
    std::fs::remove_file(cx.inbox().join(format!("{}-{}.json", delivery["ts"], delivery["id"].as_str().unwrap()))).unwrap();
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(home.join("agents/boss/inbox.log")).unwrap();
    writeln!(log, "{}", json!({ "id": delivery["id"], "state": "landed", "at": perch_core::fs_util::now_ms() })).unwrap();
    let o = release();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!kept.exists(), "explicit release deletes the completed handoff");

    // Direct delivery to a known live worker: verbatim comment + readable media/files hardlink +
    // boss gets only a one-line Notice FYI; review-* hardlinks are never served over HTTP.
    let live_dir = home.join("agents/live-worker");
    std::fs::create_dir_all(&live_dir).unwrap();
    let now_live = perch_core::fs_util::now_ms();
    std::fs::write(
        live_dir.join("status.json"),
        json!({
            "name": "live-worker", "role": "worker", "state": "idle", "headline": "Ready",
            "milestones": ["Polish"], "completed": 0, "started": now_live, "updated": now_live,
            "heartbeat": now_live, "pid": std::process::id(), "cost": 0, "tokens": 0,
            "activity": [], "activityAt": now_live, "pending": []
        })
        .to_string(),
    )
    .unwrap();
    cx.add(&["--from", "live-worker", "Direct check", "Inspect both", &pngs, &mp4s]);
    let direct = cx.reviews()[0].clone();
    let did = direct["id"].as_str().unwrap().to_string();
    let boss_before = cx.messages().len();
    assert_eq!(cx.comment(&did, 0, "Warmer highlights on still", None), 200);
    assert_eq!(cx.comment(&did, 1, "Cut 1s from clip start", None), 200);
    let wmsgs = common::inbox(&cx.env.paths(), "live-worker");
    assert_eq!(wmsgs.len(), 2, "both files delivered directly to worker: {wmsgs:?}");
    let img_msg = wmsgs.iter().find(|m| m["id"] == format!("review-{did}-0")).expect("img msg");
    let mp4_msg = wmsgs.iter().find(|m| m["id"] == format!("review-{did}-1")).expect("mp4 msg");
    assert_eq!((img_msg["from"].as_str(), img_msg["kind"].as_str()), (Some("user"), Some("message")));
    assert!(img_msg["text"].as_str().unwrap().contains("Warmer highlights on still"));
    assert!(!img_msg["text"].as_str().unwrap().contains("review-feedback"));
    let img_staged = PathBuf::from(img_msg["images"][0].as_str().unwrap());
    let mp4_staged = PathBuf::from(mp4_msg["files"][0].as_str().unwrap());
    assert!(img_staged.exists() && mp4_staged.exists());
    assert_eq!(std::fs::read(&img_staged).unwrap(), std::fs::read(&png).unwrap());
    assert_eq!(std::fs::read(&mp4_staged).unwrap(), std::fs::read(&mp4).unwrap());
    assert_eq!(mode(&img_staged), 0o600);
    assert_eq!(mode(&mp4_staged), 0o600);
    // HTTP /media/ and /files/ must reject review-* staged files (404).
    assert_eq!(cx.get(&format!("/media/{}", img_staged.file_name().unwrap().to_str().unwrap())).0, 404);
    assert_eq!(cx.get(&format!("/files/{}", mp4_staged.file_name().unwrap().to_str().unwrap())).0, 404);
    // Boss gets only one-line Notice FYIs (never MsgKind::User).
    let bmsgs = cx.messages();
    assert_eq!(bmsgs.len(), boss_before + 2);
    for idx in 0..2 {
        let fyi = bmsgs.iter().find(|m| m["id"] == format!("review-fyi-{did}-{idx}")).expect("boss FYI");
        assert_eq!((fyi["from"].as_str(), fyi["kind"].as_str()), (Some("perch"), Some("notice")));
        assert!(fyi["text"].as_str().unwrap().contains("for live-worker delivered directly:"));
        assert!(fyi["text"].as_str().unwrap().contains("FYI only, no action needed"));
    }
    // Manual release checks live-worker's inbox.log and removes both snapshot and staged file.
    assert_eq!(cx.env.run(&["review", "release", &did, "0"]).status.code(), Some(1));
    let mut wlog = std::fs::OpenOptions::new().create(true).append(true).open(live_dir.join("inbox.log")).unwrap();
    for idx in 0..2 {
        writeln!(wlog, "{}", json!({ "id": format!("review-{did}-{idx}"), "state": "landed", "at": perch_core::fs_util::now_ms() })).unwrap();
        let rel = cx.env.run(&["review", "release", &did, &idx.to_string()]);
        assert!(rel.status.success(), "{}", String::from_utf8_lossy(&rel.stderr));
    }
    assert!(!img_staged.exists() && !mp4_staged.exists());
    assert!(!home.join(format!("review-feedback/{did}-0")).exists());
    assert!(!home.join(format!("review-feedback/{did}-1")).exists());

    assert!(cx.reviews().is_empty());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    let after = cx.state();
    assert_eq!(after["approvals"][0]["id"], "review-fixture-approval");
    assert_eq!(after["questions"][0]["id"], "question");
    assert_eq!(after["chat"][0]["text"], "Synthetic chat message");
    assert!(wav.exists() && mp4.exists() && png.exists(), "mark removes only private copies");
    assert_eq!(cx.get(&url(&id, 0)).0, 404, "old link dies when reviewed");
    cx.add(&["--from", "source-worker", "Another review", "Check this still", &pngs]);
    assert_eq!(cx.reviews()[0]["source"], "source-worker");
    assert_eq!(cx.get(&url(&id, 0)).0, 404, "old link stays dead after a slot is reused");
    for _ in 1..12 {
        cx.add(&["Title", "Request", &pngs]);
    }
    cx.refuse(&["Title", "Request", &pngs], "queue is full");
    assert_eq!(cx.reviews().len(), 12);
    drop(web);
    let _web = cx.start();
    wait("12 reviews after restart", || (cx.reviews().len() == 12).then_some(()));
    assert!(!cx.reviews().iter().any(|r| r["id"] == id.as_str()));
    let count = cx.messages().len();
    assert_eq!(cx.comment(&rid, 0, "old draft", None), 404, "stale feedback cannot select a reused slot");
    assert_eq!(cx.messages().len(), count);
}

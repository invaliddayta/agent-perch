//! Port of TS `test/web-smoke.ts` against the real `perch web` binary and the built UI bundle:
//! page and assets, this machine's hardware, the same-origin and host-name guards (DNS
//! rebinding), no paths in answer ids, adopt refusing a shell, a browser terminal over a websocket
//! (input, output, sizing, passive mode, history, viewer cleanup, a closed session), and the pi
//! editor detection. No agents. Skips (loudly) when the UI bundle is not built.
mod common;

use common::ws::{Frame, Ws};
use common::{http_raw, Checks, TestEnv};
use perch_core::adopt::{editor_state, EditorState};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn out(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn dashboard_smoke() {
    let dist = common::repo_root().join("target/web-dist");
    if !dist.join("index.html").is_file() {
        eprintln!("SKIPPED: no UI bundle at {} (scripts/build-web.sh)", dist.display());
        return;
    }
    let env = TestEnv::new("e2e-web-smoke");
    let tmux = |args: &[&str]| env.tmux(args);
    assert!(tmux(&["new-session", "-d", "-s", "smoke", "-x", "120", "-y", "40", "bash --norc"]).status.success());
    let web = env.web_with(&[("PERCH_HOSTNAMES", "perch.example.org"), ("PERCH_WEB_DIST", &dist.to_string_lossy())]);
    let port = web.port().unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()));
    let addr = web.listening[0];
    let base = format!("http://127.0.0.1:{port}");
    let get = |path: &str| http_raw(port, "GET", path, &[], b"").expect(path);
    let mut c = Checks::default();

    let (code, _, html) = get("/");
    let html = String::from_utf8_lossy(&html).into_owned();
    // The Rust UI busts caches with hashed asset names (TS: main.js?b=<hash>).
    let js = html
        .split('"')
        .find(|s| s.starts_with("/assets/") && s.ends_with(".js") && s.contains('-'))
        .map(str::to_string);
    c.ok(code == 200 && js.is_some(), format!("page served with a cache-busted bundle ({js:?})"));
    c.ok(js.is_some_and(|j| get(&j).0 == 200), "bundle served");
    let font = std::fs::read_dir(dist.join("fonts")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| n.ends_with(".woff2"));
    c.ok(font.is_some_and(|f| get(&format!("/fonts/{f}")).0 == 200), "font served");
    let st = env.until("this machine's hardware in the snapshot", 10, || {
        let st = common::http_get(port, "/api/state")?;
        let hw = &st["devices"][0]["hw"];
        (st["devices"][0]["local"] == true && hw["mem"]["total"].as_f64() > Some(0.0) && hw["cpu"].as_f64() >= Some(0.0) && hw["cores"].as_u64() > Some(0) && hw["uptime"].as_u64() > Some(0)).then_some(st)
    });
    c.ok(true, "this machine's hardware (CPU, RAM, swap, uptime)");
    c.ok(st["unmanaged"].as_array().is_some_and(|u| u.iter().any(|t| t["name"] == "smoke")), "tmux session listed as unmanaged");
    let local = st["devices"][0].as_object().unwrap();
    c.ok(!local.contains_key("agents") && !local.contains_key("since"), "local device without node-only fields (as TS)");
    c.ok(st["version"].as_str().is_some_and(|v| v.len() > 9), format!("a version for the reload notice ({})", st["version"]));
    c.ok(st["secureUrl"].is_null(), "no HTTPS with PERCH_TLS=off (the TLS listener is in perch-web/tests/web.rs)");

    // DNS rebinding: a page on a foreign name that resolves here has Origin == Host, so only the name gives it away.
    let raw = |host: &str, method: &str, path: &str| {
        let o = format!("http://{host}");
        http_raw(port, method, path, &[("host", host), ("origin", &o)], b"").map(|r| r.0).unwrap_or(0)
    };
    c.ok(raw(&format!("rebind.evil.example:{port}"), "GET", "/api/state") == 421, "foreign host name refused (GET, DNS rebinding)");
    c.ok(raw("rebind.evil.example", "POST", "/api/tap") == 421, "foreign host name refused (same-origin POST)");
    c.ok(
        [format!("localhost:{port}"), format!("127.0.0.1:{port}"), format!("[::1]:{port}")].iter().all(|h| raw(h, "GET", "/api/usage") == 200),
        "localhost and IP literals served",
    );
    c.ok(raw("perch.example.org", "GET", "/api/usage") == 200, "PERCH_HOSTNAMES served");

    // /api/answer looks the id up as a file name: no paths.
    let decoy = env.home.join("decoy.json");
    std::fs::write(&decoy, json!({ "id": "../decoy", "question": "q", "worker": "w" }).to_string()).unwrap();
    let (code, _, _) = http_raw(port, "POST", "/api/answer", &[("content-type", "application/json")], br#"{"id":"../decoy","text":"x"}"#).unwrap();
    let d: Value = serde_json::from_str(&std::fs::read_to_string(&decoy).unwrap()).unwrap();
    c.ok(code == 400 && d.get("answered").is_none(), "answer id with a path refused, nothing written");
    let (code, _, _) = http_raw(port, "POST", "/api/chat", &[("origin", "https://evil.example"), ("content-type", "text/plain")], br#"{"text":"rm -rf"}"#).unwrap();
    c.ok(code == 403, "cross-origin POST refused");
    let (code, _, body) = http_raw(port, "POST", "/api/adopt", &[("content-type", "application/json")], br#"{"session":"smoke","name":"smoke"}"#).unwrap();
    let e = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null)["error"].as_str().unwrap_or("").to_string();
    c.ok(code == 400 && e.contains("no pi"), format!("adopt of a shell refused with a reason: {e}"));

    // Terminal: attach, type, see the output; the real session keeps its size (nobody else attached → fit).
    let mut ws = Ws::connect(addr, "/api/term?session=smoke&cols=70&rows=20", Some(&base)).expect("terminal websocket");
    ws.set_timeout(Duration::from_millis(200));
    let (mut text, mut grids) = (String::new(), Vec::<Value>::new());
    let mut pump = |ws: &mut Ws, until: &dyn Fn(&str) -> bool, secs: u64| {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end && !until(&text) {
            match ws.next() {
                Some(Frame::Binary(b)) => text.push_str(&String::from_utf8_lossy(&b)),
                Some(Frame::Text(t)) => {
                    if let Ok(m) = serde_json::from_str::<Value>(&t)
                        && m["t"] == "grid"
                    {
                        grids.push(m);
                    }
                }
                Some(Frame::Close(_)) => break,
                None => {}
            }
        }
    };
    pump(&mut ws, &|_| false, 1);
    ws.text(&json!({ "t": "in", "d": "echo perch-$((6*7))\r" }).to_string());
    pump(&mut ws, &|t| t.contains("perch-42"), 4);
    c.ok(text.contains("perch-42"), "typed into the terminal and saw the output");
    c.ok(grids.first().is_some_and(|g| g["cols"] == 70 && g["shared"] == false), format!("alone: fits the browser ({:?})", grids.first()));
    let size = out(&tmux(&["display-message", "-p", "-t", "=smoke:", "#{window_width}x#{window_height}"]));
    c.ok(size == "70x20", format!("window follows the browser when nobody else is attached ({size})"));
    c.ok(out(&tmux(&["show-options", "-v", "-t", "=smoke:", "status"])) != "off", "the real session's options are untouched");
    ws.text(&json!({ "t": "mode", "mode": "passive" }).to_string());
    std::thread::sleep(Duration::from_millis(400));
    let flags = out(&tmux(&["list-clients", "-F", "#{client_session} #{client_flags}"]));
    c.ok(flags.lines().any(|l| l.starts_with("__perch_view_") && l.contains("ignore-size")), format!("a hidden page stops sizing the window ({flags})"));
    let hist = common::http_get(port, "/api/history?session=smoke").unwrap_or(Value::Null);
    c.ok(hist["text"].as_str().is_some_and(|t| t.contains("perch-42")), "history has the scrollback");
    ws.close();
    drop(ws);
    let viewers = || out(&tmux(&["list-sessions", "-F", "#{session_name}"])).contains("__perch_view_");
    let end = Instant::now() + Duration::from_secs(5);
    while viewers() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    c.ok(!viewers(), "viewer session cleaned up");

    // The session is closed while a browser shows it: the viewer must not keep its windows alive.
    assert!(tmux(&["new-session", "-d", "-s", "smoke2", "-x", "80", "-y", "24", "bash --norc"]).status.success());
    let mut ws2 = Ws::connect(addr, "/api/term?session=smoke2&cols=80&rows=24", Some(&base)).expect("terminal websocket");
    std::thread::sleep(Duration::from_millis(800));
    tmux(&["kill-session", "-t", "=smoke2"]);
    ws2.set_timeout(Duration::from_secs(5));
    let mut code = 0;
    while let Some(f) = ws2.next() {
        if let Frame::Close(cd) = f {
            code = cd;
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(300));
    c.ok(code == 1000 && !viewers(), format!("terminal of a closed session ends ({code}), and its viewer goes"));

    // pi editor detection on captured screens.
    let rule = "─".repeat(40);
    c.ok(editor_state(&format!("hi\n{rule}\n\n{rule}\n{rule}\n\n{rule}\n~/x\n$0.01")) == EditorState::Idle, "idle pi with an empty editor");
    c.ok(editor_state(&format!("hi\n── ⠇ Working {rule}\n\n{rule}\n~/x")) == EditorState::Busy, "working pi");
    c.ok(editor_state(&format!("hi\n{rule}\nhalf a thought\n{rule}\n~/x")) == EditorState::Typed, "pi with unsent text");
    c.ok(editor_state("$ ls\nfoo bar") == EditorState::Unknown, "not a pi screen");
    drop(web);
    c.finish();
}

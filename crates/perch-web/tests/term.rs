//! Browser terminals over a PTY on an isolated tmux server (`PERCH_TMUX_SOCKET=perch-test-<pid>-0`).

mod common;
use common::*;
use serde_json::{json, Value};
use std::process::Command;
use std::time::{Duration, Instant};

fn tmux(sock: &str, args: &[&str]) -> (bool, String) {
    let o = Command::new("tmux").args(["-L", sock, "-f", "/dev/null"]).args(args).output().unwrap();
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned())
}

unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

struct KillServer(String);
impl Drop for KillServer {
    fn drop(&mut self) {
        // Our own per-process socket: never a shared one.
        assert!(self.0.starts_with("perch-test-"));
        let _ = Command::new("tmux").args(["-L", &self.0, "kill-server"]).output();
        let dir = std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into());
        let _ = std::fs::remove_file(format!("{dir}/tmux-{}/{}", unsafe { libc_getuid() }, self.0));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_roundtrip() {
    let sock = isolate();
    let _guard = KillServer(sock.clone());
    assert!(tmux(&sock, &["new-session", "-d", "-s", "work", "-x", "80", "-y", "24", "sh"]).0);
    let s = serve().await;
    let addr = s.addr;

    // Validation before the upgrade.
    let e = Ws::connect(addr, "/api/term?session=nope", None).err().unwrap();
    assert!(e.starts_with("HTTP/1.1 400") && e.contains("no tmux session named nope"), "{e}");
    let e = Ws::connect(addr, "/api/term?session=__x", None).err().unwrap();
    assert!(e.contains("{\"error\":\"bad session\"}"), "{e}");

    let mut ws = tokio::task::spawn_blocking(move || Ws::connect(addr, "/api/term?session=work&cols=100&rows=30", None).unwrap()).await.unwrap();
    let (ws, out) = tokio::task::spawn_blocking(move || {
        let g = ws.next_json().unwrap();
        assert_eq!(g["t"], "grid");
        assert_eq!((g["cols"].as_u64(), g["rows"].as_u64(), g["shared"].as_bool()), (Some(100), Some(30), Some(false)));
        ws.text(&json!({"t":"in","d":"echo hi-$((40+2))\r"}).to_string());
        let mut out = String::new();
        let t = Instant::now();
        while !out.contains("hi-42") && t.elapsed() < Duration::from_secs(10) {
            match ws.next() {
                Some(Frame::Binary(b)) => out.push_str(&String::from_utf8_lossy(&b)),
                Some(Frame::Text(_)) => {}
                _ => break,
            }
        }
        ws.text(r#"{"t":"ping"}"#);
        let pong = loop {
            match ws.next() {
                Some(Frame::Text(t)) => break serde_json::from_str::<Value>(&t).unwrap(),
                Some(Frame::Binary(_)) => continue,
                _ => panic!("closed"),
            }
        };
        assert_eq!(pong, json!({"t":"pong"}));
        // Resize: a new grid.
        ws.text(&json!({"t":"size","cols":90,"rows":20}).to_string());
        let g = ws.next_json().unwrap();
        assert_eq!((g["cols"].as_u64(), g["rows"].as_u64()), (Some(90), Some(20)));
        (ws, out)
    })
    .await
    .unwrap();
    assert!(out.contains("hi-42"), "{out}");
    let (ok, list) = tmux(&sock, &["list-sessions", "-F", "#{session_name}"]);
    assert!(ok && list.lines().any(|l| l.starts_with("__perch_view_")), "{list}");

    // History (scrollback) and the snapshot's unmanaged list.
    let v: Value = client().get(s.url("/api/history?session=work")).send().await.unwrap().json().await.unwrap();
    assert!(v["text"].as_str().unwrap().contains("hi-42"));
    let st: Value = client().get(s.url("/api/state")).send().await.unwrap().json().await.unwrap();
    let un = st["unmanaged"].as_array().unwrap();
    // The TS shape (web/server.ts `unmanaged`): tmux fields in ms, adoptable presences.
    let w = un.iter().find(|u| u["name"] == "work").unwrap_or_else(|| panic!("{un:?}"));
    assert_eq!(w["command"], "sh", "{w}");
    assert!(w["path"].is_string() && w["pid"].as_u64().unwrap() > 0, "{w}");
    assert!(w["created"].as_u64().unwrap() > 1_600_000_000_000 && w["activity"].as_u64().unwrap() >= w["created"].as_u64().unwrap(), "{w}");
    assert_eq!(w["adoptable"], json!([]), "{w}");
    assert!(w.get("pending").is_none(), "{w}");

    // Closing the socket ends the viewer session.
    drop(ws);
    let t = Instant::now();
    loop {
        let (_, list) = tmux(&sock, &["list-sessions", "-F", "#{session_name}"]);
        if !list.lines().any(|l| l.starts_with("__perch_view_")) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "viewer left behind: {list}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(tmux(&sock, &["has-session", "-t", "=work"]).0, "the real session must stay");

    // The session ends: the terminal says so and closes.
    let mut ws = tokio::task::spawn_blocking(move || Ws::connect(addr, "/api/term?session=work", None).unwrap()).await.unwrap();
    tmux(&sock, &["kill-session", "-t", "=work"]);
    let end = tokio::task::spawn_blocking(move || {
        let mut msgs = vec![];
        while let Some(f) = ws.next() {
            match f {
                Frame::Text(t) => msgs.push(t),
                Frame::Close(c) => {
                    msgs.push(format!("close {c}"));
                    break;
                }
                _ => {}
            }
        }
        msgs
    })
    .await
    .unwrap();
    assert!(end.iter().any(|m| m.starts_with("close")), "{end:?}");
    s.stop().await;
}

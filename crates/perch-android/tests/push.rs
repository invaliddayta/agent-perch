//! The `/api/push` link against a fake perch: headers (X-Perch-App, Last-Event-ID, Accept),
//! hello on a fresh install, notify events to notifications, the stream ending → offline line and
//! reconnect with Last-Event-ID, kick, stop.

mod common;

use common::*;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait(mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn push_link_end_to_end() {
    let relay = Relay::start();
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(FakeHost::default());
    let e = engine_with(&relay, host.clone(), dir.path(), 31);
    {
        let mut s = relay.st.lock().unwrap();
        s.push = vec![
            // first connection: hello (fresh install starts at 7), then one event, a heartbeat
            "retry: 5000\nevent: hello\ndata: {\"last\":7}\n\n: hb\n\nid: 8\nevent: notify\ndata: {\"id\":8,\"at\":5,\"kind\":\"question\",\"tag\":\"q:1\",\"title\":\"Q\",\"body\":\"B\",\"link\":\"/#/boss\"}\n\n".into(),
            // second: replay after 8, a closed event, a bad event that must not kill the link
            "event: hello\ndata: {\"last\":10}\n\nid: 9\nevent: notify\ndata: {\"kind\":\"closed\",\"tag\":\"q:1\"}\n\nid: x\nevent: notify\ndata: nope\n\nid: 10\nevent: notify\ndata: {\"kind\":\"dead\",\"tag\":\"w:a\",\"title\":\"a died\"}\n\n".into(),
            // later connections: only a heartbeat
            ": hb\n\n".into(),
        ];
        s.version = Some(json!({"versionCode": 31, "versionName": "0.31 (abc1234)", "sha256": ""}));
    }
    e.push_start();
    assert!(
        wait(|| e.prefs_snapshot().last_event_id == 8),
        "first stream handled"
    );
    let n = host.wait_op("notify", 1);
    assert_eq!(
        (n[0]["tag"].as_str(), n[0]["channel"].as_str()),
        (Some("q:1"), Some("questions"))
    );

    // the stream ends: offline line with the reason and the backoff, then a kick reconnects at once
    assert!(wait(|| e.link().starts_with("offline: ")));
    assert_eq!(
        e.link(),
        "offline: EOFException: server closed the stream (retry in 2 s)"
    );
    let t0 = Instant::now();
    e.push_kick();
    assert!(wait(|| relay.seen("api/push").len() >= 2));
    assert!(
        t0.elapsed() < Duration::from_millis(1500),
        "a kick skips the backoff"
    );
    assert!(
        wait(|| e.prefs_snapshot().last_event_id == 10),
        "second stream handled"
    );
    assert_eq!(host.ops("cancel"), vec![json!({"tag": "q:1"})]);
    assert!(
        host.wait_op("notify", 2)
            .iter()
            .any(|n| n["publicText"] == "A worker died")
    );

    let seen = relay.seen("api/push");
    let first = &seen[0];
    assert_eq!(first.header("Accept"), Some("text/event-stream"));
    assert_eq!(
        first.header("X-Perch-App"),
        Some("31; 0.31 (abc1234); Pixel 9 Pro, Android 16")
    );
    assert_eq!(
        first.header("Last-Event-ID"),
        None,
        "a fresh install sends none"
    );
    assert_eq!(seen[1].header("Last-Event-ID"), Some("8"));

    // connected: status line, the new build reported itself once, the hourly update check ran
    let status: Vec<String> = host
        .ops("status")
        .iter()
        .map(|s| s["text"].as_str().unwrap().to_string())
        .collect();
    assert!(
        status.contains(&"connected since 10:42 · tap for settings".to_string()),
        "{status:?}"
    );
    let reports = relay.wait_seen("api/app/install", 1);
    assert_eq!(reports.len(), 1, "running is reported once per build");
    assert_eq!(reports[0].body["step"], "running");
    assert_eq!(reports[0].body["msg"], "first start");
    assert!(
        relay.wait_seen("app/version", 1).len() == 1,
        "update check at most hourly"
    );
    // the wake lock is released after every event
    let wakes = host.ops("wake");
    assert_eq!(
        wakes.iter().filter(|w| w["on"] == true).count(),
        wakes.iter().filter(|w| w["on"] == false).count()
    );
    assert!(
        host.ops("log")
            .iter()
            .any(|l| l["msg"].as_str().unwrap().starts_with("bad event"))
    );

    e.push_stop();
    assert!(wait(|| !e.push_running()), "the loop ends on stop");
}

#[test]
fn offline_server_backs_off() {
    // nothing listens on this port
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let relay = Relay::start();
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(FakeHost::default());
    let e = engine_with(&relay, host.clone(), dir.path(), 1);
    e.set_server(&format!("https://127.0.0.1:{port}")).unwrap();
    e.push_start();
    assert!(wait(|| e.link().starts_with(
        "offline: ConnectException: Failed to connect to 127.0.0.1:"
    )));
    assert!(e.link().ends_with("(retry in 2 s)"), "{}", e.link());
    assert!(
        wait(|| e.link().ends_with("(retry in 4 s)")),
        "{}",
        e.link()
    );
    e.push_stop();
    assert!(wait(|| !e.push_running()));
    assert_eq!(e.call("pushWanted", &json!({}))["wanted"], true);
    // a server reporting an error status
    assert!(e.set_server("http://x").is_err());
}

#[test]
fn foreground_suppresses_and_clears_boss_notifications_and_dedups_event_ids() {
    let relay = Relay::start();
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(FakeHost::default());
    let e = engine_with(&relay, host.clone(), dir.path(), 31);

    // Initialize last_event_id via hello.
    e.dispatch("hello", None, r#"{"last":10}"#);
    assert_eq!(e.prefs_snapshot().last_event_id, 10);

    // App in background: boss notification posts normally.
    e.dispatch(
        "notify",
        Some("11"),
        r#"{"id":11,"at":1,"kind":"boss","tag":"chat:11","title":"perch boss","body":"first"}"#,
    );
    assert_eq!(e.prefs_snapshot().last_event_id, 11);
    assert_eq!(host.ops("notify").len(), 1);
    assert_eq!(host.ops("notify")[0]["tag"], "chat:11");

    // Duplicate or older event IDs are skipped and never move last_event_id backwards.
    e.dispatch(
        "notify",
        Some("11"),
        r#"{"id":11,"at":1,"kind":"boss","tag":"chat:11","title":"perch boss","body":"first"}"#,
    );
    e.dispatch(
        "notify",
        Some("9"),
        r#"{"id":9,"at":1,"kind":"boss","tag":"chat:9","title":"perch boss","body":"older"}"#,
    );
    assert_eq!(e.prefs_snapshot().last_event_id, 11);
    assert_eq!(host.ops("notify").len(), 1, "duplicate/older ids must not re-notify");

    // Becoming visible cancels active boss notifications.
    e.call("visible", &json!({"visible": true}));
    assert_eq!(host.ops("cancelChannel"), vec![json!({"channel": "boss"})]);

    // While visible: boss chat notification is suppressed, but last_event_id still advances & persists.
    e.dispatch(
        "notify",
        Some("12"),
        r#"{"id":12,"at":2,"kind":"boss","tag":"chat:12","title":"perch boss","body":"read in app"}"#,
    );
    assert_eq!(e.prefs_snapshot().last_event_id, 12);
    assert_eq!(host.ops("notify").len(), 1, "boss notification suppressed while visible");

    // While visible: questions and approvals are NEVER suppressed, and approvals still emit receipts.
    e.dispatch(
        "notify",
        Some("13"),
        r#"{"id":13,"at":3,"kind":"question","tag":"q:13","title":"Q","body":"Deploy?"}"#,
    );
    e.dispatch(
        "notify",
        Some("14"),
        r#"{"id":14,"at":4,"kind":"approval","tag":"a:kp-14","title":"Approve","body":"Secret"}"#,
    );
    assert_eq!(e.prefs_snapshot().last_event_id, 14);
    assert_eq!(host.ops("notify").len(), 3);
    assert_eq!(host.ops("notify")[1]["tag"], "q:13");
    assert_eq!(host.ops("notify")[2]["tag"], "a:kp-14");
    let receipts = relay.wait_seen("api/approvals/kp-14/notified", 1);
    assert_eq!(receipts.len(), 1, "approval receipt still sent while visible");

    // Leaving foreground: no extra cancelChannel, and next boss event notifies normally.
    e.call("visible", &json!({"visible": false}));
    assert_eq!(host.ops("cancelChannel").len(), 1);
    e.dispatch(
        "notify",
        Some("15"),
        r#"{"id":15,"at":5,"kind":"boss","tag":"chat:15","title":"perch boss","body":"after close"}"#,
    );
    assert_eq!(e.prefs_snapshot().last_event_id, 15);
    assert_eq!(host.ops("notify").len(), 4);
    assert_eq!(host.ops("notify")[3]["tag"], "chat:15");

    // Process restart (re-opening prefs from disk) preserves last_event_id = 15 so 12..15 never replay.
    let host2 = Arc::new(FakeHost::default());
    let e2 = engine_with(&relay, host2.clone(), dir.path(), 31);
    assert_eq!(e2.prefs_snapshot().last_event_id, 15);
    e2.dispatch(
        "notify",
        Some("15"),
        r#"{"id":15,"at":5,"kind":"boss","tag":"chat:15","title":"perch boss","body":"after close"}"#,
    );
    assert!(host2.ops("notify").is_empty());

    // Server notify log reset (hello.last < last_event_id) resets last_event_id so future events arrive.
    e2.dispatch("hello", None, r#"{"last":0}"#);
    assert_eq!(e2.prefs_snapshot().last_event_id, 0);
    e2.dispatch(
        "notify",
        Some("1"),
        r#"{"id":1,"at":6,"kind":"boss","tag":"chat:1","title":"perch boss","body":"fresh"}"#,
    );
    assert_eq!(e2.prefs_snapshot().last_event_id, 1);
    assert_eq!(host2.ops("notify").len(), 1);
}

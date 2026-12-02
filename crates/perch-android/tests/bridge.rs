//! The WebView bridge (`perchApp`, `perchInsets`, `perchApprovalResult`), link routing, the
//! offline page and the settings screen: all strings and decisions come from the engine.

mod common;

use common::*;
use perch_android::Engine;
use serde_json::{Value, json};
use std::sync::Arc;

fn engine() -> (Relay, Arc<Engine>, tempfile::TempDir) {
    let relay = Relay::start();
    let dir = tempfile::tempdir().unwrap();
    let e = engine_with(&relay, Arc::new(FakeHost::default()), dir.path(), 12);
    e.set_server("https://perch.tail.ts.net:4331").unwrap();
    (relay, e, dir)
}

#[test]
fn routes_targets_and_intents() {
    let (_r, e, _d) = engine();
    let route = |u: &str| {
        e.call("route", &json!({"url": u}))["route"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(route("https://perch.tail.ts.net:4331/#/boss"), "web");
    assert_eq!(
        route("https://perch.tail.ts.net/#/boss"),
        "external",
        "another port is another server"
    );
    assert_eq!(
        route("http://perch.tail.ts.net:4331/"),
        "external",
        "never plain http"
    );
    assert_eq!(route("https://evil.example:4331/"), "external");
    assert_eq!(route("perch-app://settings"), "settings");
    assert_eq!(
        e.call(
            "sameServer",
            &json!({"url": "https://perch.tail.ts.net:4331/x"})
        )["same"],
        true
    );
    assert_eq!(
        e.call("target", &json!({"link": "/#/approvals"}))["url"],
        "https://perch.tail.ts.net:4331/#/approvals"
    );
    assert_eq!(
        e.call("target", &json!({"link": "approvals"}))["url"],
        "https://perch.tail.ts.net:4331/"
    );
    assert_eq!(
        e.call("target", &json!({}))["url"],
        "https://perch.tail.ts.net:4331/"
    );
    assert_eq!(
        e.call("intentLink", &json!({"link": "/#/boss"})),
        json!({"js": "location.hash=\"#\\/boss\""})
    );
    assert_eq!(
        e.call("intentLink", &json!({"link": "/x"})),
        json!({"load": "https://perch.tail.ts.net:4331/x"})
    );
    assert_eq!(e.call("intentLink", &json!({"link": ""})), json!({}));
    for (s, want) in [
        ("approvals", "approvals"),
        ("notifications", "notifications"),
        ("battery", "battery"),
        ("x", "settings"),
    ] {
        assert_eq!(e.call("openScreen", &json!({"screen": s}))["screen"], want);
    }
}

#[test]
fn bridge_strings() {
    let (_r, e, _d) = engine();
    assert_eq!(
        e.call("insetsCss", &json!({}))["css"],
        "{\"t\":0,\"b\":0,\"l\":0,\"r\":0,\"kb\":0}"
    );
    let r = e.call(
        "insets",
        &json!({"t": 140, "b": 63, "l": 0, "r": 0, "kb": 0, "density": 2.625}),
    );
    assert_eq!(
        r["css"],
        "{\"t\":53.3,\"b\":24.0,\"l\":0.0,\"r\":0.0,\"kb\":0.0}"
    );
    assert_eq!(
        r["js"],
        "window.perchInsets&&window.perchInsets({\"t\":53.3,\"b\":24.0,\"l\":0.0,\"r\":0.0,\"kb\":0.0})"
    );
    let js = e.call(
        "approvalResultJs",
        &json!({"id": "kp-1", "msg": "Released \"x\"</script>"}),
    )["js"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        js,
        "window.perchApprovalResult&&perchApprovalResult(\"kp-1\",\"Released \\\"x\\\"<\\/script>\")"
    );
    let v: Value =
        serde_json::from_str(e.call("version", &json!({}))["json"].as_str().unwrap()).unwrap();
    assert_eq!(
        v,
        json!({"name": "0.12 (abc1234)", "code": 12, "update": "", "link": "not started"})
    );
    let html = e.call("errorPage", &json!({"description": "net::ERR_<x>"}))["html"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(html.contains("<h3>perch is not reachable</h3><p>net::ERR_&lt;x&gt;</p>"));
    assert!(html.contains("href='https://perch.tail.ts.net:4331/'>Try again</a>"));
    assert!(html.contains("href='perch-app://settings'>Settings</a>"));
    assert_eq!(
        e.call("keyError", &json!({"invalidated": true}))["say"],
        "Phone key invalidated (a fingerprint was added or removed): re-enroll this phone from your trust authority"
    );
    assert_eq!(
        e.call("keyError", &json!({"error": "java.security.X: y"}))["say"],
        "Phone key error: java.security.X: y"
    );
    assert_eq!(
        e.call("statusText", &json!({"link": "connecting"}))["text"],
        "connecting · tap for settings"
    );
    assert_eq!(
        e.call("statusText", &json!({"link": "x"}))["approvals"],
        "Approvals"
    );
    assert_eq!(
        e.call("channels", &json!({}))["channels"][0]["id"],
        "service"
    );
    assert_eq!(e.call("nope", &json!({}))["error"], "unknown op nope");
}

#[test]
fn settings_screen() {
    let (_r, e, _d) = engine();
    assert_eq!(
        e.settings_state(false),
        "Link: not started\nBattery exemption: NO (notifications will be late)\nApp: 0.12 (abc1234) (12)"
    );
    assert_eq!(
        e.call("setServer", &json!({"url": "http://x"}))["error"],
        "must start with https://"
    );
    assert_eq!(
        e.call("setServer", &json!({"url": " https://h.ts.net "}))["ok"],
        true
    );
    assert_eq!(e.call("server", &json!({}))["server"], "https://h.ts.net/");
    assert_eq!(
        e.call("settingsState", &json!({"batteryExempt": true}))["text"],
        "Link: not started\nBattery exemption: yes\nApp: 0.12 (abc1234) (12)"
    );
}

#[test]
fn init_config_and_legacy_prefs() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({"filesDir": dir.path(), "cacheDir": dir.path(), "defaultServer": "", "versionCode": 7, "versionName": "0.7 (x)", "device": "P, Android 16"});
    let c = perch_android::jni_api::config_from(&cfg);
    assert_eq!(
        (c.version_code, c.default_server.as_str(), c.device.as_str()),
        (7, "", "P, Android 16")
    );
    let legacy = json!({"server": "https://old.ts.net", "laptopKey": "PIN", "answered": "{\"kp-1\":9999999999999}", "lastEventId": 3});
    let e = Engine::new(
        c,
        Some(&legacy),
        Arc::new(perch_android::NoHost),
        perch_android::http::Http::default(),
        perch_android::engine::system_clock(),
    );
    assert_eq!(e.server(), "https://old.ts.net/");
    let d = e.prefs_snapshot();
    assert_eq!((d.laptop_key.as_str(), d.last_event_id), ("PIN", 3));
    assert!(d.answered.contains_key("kp-1"));
    // no server configured: the push service is not wanted
    let c2 = perch_android::jni_api::config_from(
        &json!({"filesDir": tempfile::tempdir().unwrap().keep()}),
    );
    let e2 = Engine::new(
        c2,
        None,
        Arc::new(perch_android::NoHost),
        perch_android::http::Http::default(),
        perch_android::engine::system_clock(),
    );
    assert_eq!(e2.call("pushWanted", &json!({}))["wanted"], false);
}

/// Android's share sheet: the shim's copies go to the page once, each behind an address only
/// the app answers, and nothing but those copies can be named.
#[test]
fn shared_files_and_text_reach_the_page_once() {
    let (_r, e, d) = engine();
    let dir = d.path().join("cache/share/1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("0"), b"png").unwrap();
    std::fs::write(dir.join("1"), b"%PDF").unwrap();
    std::fs::write(d.path().join("files/secret"), b"x").unwrap();
    let p = |n: &str| dir.join(n).to_str().unwrap().to_string();
    assert_eq!(e.call("shareTake", &json!({}))["json"], "{\"files\":[],\"text\":\"\"}");

    let r = e.call(
        "share",
        &json!({"subject": "A page", "text": "https://example.org/a", "files": [
            {"path": p("0"), "name": "Screenshot_1.png", "mime": "image/png"},
            {"path": p("1"), "name": "../../x/report.pdf", "mime": ""},
            {"path": d.path().join("files/secret").to_str().unwrap(), "name": "s", "mime": "text/plain"},
            {"path": format!("{}/../../files/secret", dir.display()), "name": "s", "mime": "text/plain"},
            {"path": p("9"), "name": "gone", "mime": "text/plain"},
        ]}),
    );
    assert_eq!(r["js"], "window.perchShared&&perchShared()");
    assert_eq!(r["say"], "perch could read only 2 of 5 shared files");

    let take = || -> Value { serde_json::from_str(e.call("shareTake", &json!({}))["json"].as_str().unwrap()).unwrap() };
    let v = take();
    assert_eq!(v["text"], "A page\nhttps://example.org/a");
    let files = v["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["name"], "Screenshot_1.png");
    assert_eq!(files[0]["type"], "image/png");
    assert_eq!(files[1]["name"], "report.pdf");
    assert_eq!(files[1]["type"], "application/octet-stream");
    assert_eq!(take(), json!({"text": "", "files": []}), "taken once");

    let url = files[1]["url"].as_str().unwrap();
    assert!(url.starts_with("/app-share/") && url.len() == 11 + 32, "{url}");
    let file = |u: String| e.call("shareFile", &json!({"url": u}));
    assert_eq!(
        file(format!("https://perch.tail.ts.net:4331{url}?x=1")),
        json!({"path": p("1"), "mime": "application/octet-stream"})
    );
    assert_eq!(file(format!("https://evil.example:4331{url}")), json!({}), "only the perch page");
    assert_eq!(file(format!("http://perch.tail.ts.net:4331{url}")), json!({}));
    assert_eq!(file("https://perch.tail.ts.net:4331/app-share/".into()), json!({}));
    assert_eq!(file("https://perch.tail.ts.net:4331/app-share/00".into()), json!({}));
    assert_eq!(file("https://perch.tail.ts.net:4331".into()), json!({}));

    // A link alone; then nothing readable.
    let r = e.call("share", &json!({"text": "https://example.org/b"}));
    assert_eq!(r, json!({"js": "window.perchShared&&perchShared()"}));
    assert_eq!(take(), json!({"text": "https://example.org/b", "files": []}));
    assert_eq!(e.call("share", &json!({}))["say"], "Nothing to share with perch");
    assert_eq!(
        e.call("share", &json!({"files": [{"path": "/etc/hostname", "name": "h", "mime": ""}]})),
        json!({"say": "perch could not read what was shared"})
    );
}

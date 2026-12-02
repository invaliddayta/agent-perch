//! Port of the HTTP half of TS `test/recovery.ts` (the library half is the unit test in
//! `perch-core/src/recovery.rs`): the real `POST /api/recover` handler and launcher start an
//! isolated tmux recovery worker whose `pi` is an inert stand-in; cross-origin and model
//! validation; double launch refused; the snapshot shows the recovery; Settings drops old keys;
//! duplicate protection and the helper survive a dashboard restart; target history untouched.
mod common;

use common::{http_raw, TestEnv};
use serde_json::{json, Value};
use std::time::Duration;

fn post(port: u16, path: &str, body: &Value, origin: &str) -> (u16, Value) {
    let b = body.to_string();
    let (code, _, out) = http_raw(port, "POST", path, &[("origin", origin), ("content-type", "application/json")], b.as_bytes()).expect("http");
    (code, serde_json::from_slice(&out).unwrap_or(Value::Null))
}

#[test]
fn recovery_over_http() {
    let env = TestEnv::new("e2e-recovery");
    let paths = env.paths();
    let root = &env.root;
    // The inert pi: records its arguments, then sleeps.
    std::fs::write(root.join("bin/pi"), "#!/usr/bin/env bash\nprintf '%s\\n' \"$@\" > \"$PERCH_HOME/fake-pi-args.txt\"\nsleep 120\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root.join("bin/pi"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let source = format!(
        "{}\n{}\n",
        json!({ "type": "session", "version": 3, "id": "test-session", "cwd": root }),
        json!({ "type": "message", "id": "healthy", "parentId": null, "message": { "role": "assistant", "content": [{ "type": "text", "text": "Ready" }], "stopReason": "stop" } })
    );
    let session_file = root.join("adopted-session.jsonl");
    std::fs::write(&session_file, &source).unwrap();
    std::fs::create_dir_all(paths.session_dir("boss")).unwrap();
    std::fs::write(paths.session_dir("boss").join("older.jsonl"), &source).unwrap();
    std::fs::write(paths.run_script("boss"), "#!/bin/bash\necho target\n").unwrap();
    let target = json!({ "name": "boss", "role": "boss", "state": "error", "pid": std::process::id(), "started": perch_core::fs_util::now_ms(),
        "sessionFile": session_file, "error": "test failure" });
    std::fs::write(paths.status("boss"), target.to_string()).unwrap();
    let models: Vec<Value> = ["test/helper", "test/other"]
        .iter()
        .map(|id| json!({ "id": id, "thinking": ["off", "medium", "high"], "provider": "test", "name": "Helper" }))
        .collect();
    // Rust needs `updated` in models.json (TS read `.models` alone); perch always writes it.
    std::fs::write(paths.models(), json!({ "updated": 1, "models": models }).to_string()).unwrap();
    std::fs::write(paths.settings(), json!({ "worker": { "model": "test/helper", "thinking": "high" } }).to_string()).unwrap();
    let request = json!({ "target": "boss", "model": "test/helper", "info": "Preserve the worker queue.\nLiteral 'quotes' and $(not-a-command)." });

    let has_session = |name: &str| env.tmux(&["has-session", "-t", &format!("={name}")]).status.success();
    let mut c = common::Checks::default();
    let mut web = env.web();
    let port = web.port().unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()));
    let base = format!("http://127.0.0.1:{port}");
    let st = common::http_get(port, "/api/state").unwrap();
    assert_eq!(st["home"].as_str(), Some(&*env.home.to_string_lossy()), "the dashboard is ours");

    c.ok(post(port, "/api/recover", &request, "https://other.example").0 == 403, "cross-origin recovery refused");
    c.ok(post(port, "/api/recover", &json!({ "target": "boss", "model": "unknown/model" }), &base).0 == 400, "HTTP validates model");
    c.ok(post(port, "/api/recover", &json!({ "target": "boss", "model": "test/helper", "thinking": 12 }), &base).0 == 400, "invalid thinking type refused");
    let mut other = request.clone();
    other["model"] = json!("test/other");
    other["thinking"] = json!("medium");
    let (code, http) = post(port, "/api/recover", &other, &base);
    let worker = http["recovery"]["worker"].as_str().unwrap_or("").to_string();
    c.ok(code == 200 && !worker.is_empty() && has_session(&worker), format!("HTTP starts an actual isolated tmux recovery worker without the boss ({code} {http})"));
    let args_file = env.home.join("fake-pi-args.txt");
    let args = env.until("fake pi started", 10, || std::fs::read_to_string(&args_file).ok().filter(|a| !a.is_empty()));
    c.ok(
        args.contains("--model\ntest/other\n--thinking\nmedium") && args.contains(&*paths.brief(&worker).to_string_lossy()),
        format!("launcher passes selected model, thinking and recovery brief to pi: {args}"),
    );
    c.ok(post(port, "/api/recover", &request, &base).0 == 400, "HTTP double launch refused");
    let st = common::http_get(port, "/api/state").unwrap();
    c.ok(
        st["recoveries"].as_array().is_some_and(|r| r.iter().any(|r| r["worker"] == worker.as_str() && r["active"] == true && r["backup"].is_string())),
        format!("dashboard snapshot exposes recovery progress and backup: {}", st["recoveries"]),
    );
    let (_, saved) = post(port, "/api/settings", &json!({ "settings": { "userName": "Tester", "overrides": {} } }), &base);
    let file: Value = serde_json::from_str(&std::fs::read_to_string(paths.settings()).unwrap()).unwrap();
    c.ok(
        saved["settings"]["userName"] == "Tester" && saved["settings"].get("overrides").is_none() && file.get("overrides").is_none(),
        "saving Settings drops old keys (overrides) instead of storing them",
    );
    drop(web);
    web = env.web();
    let port = web.port().unwrap_or_else(|| panic!("perch web did not come up again: {}", web.log()));
    let base = format!("http://127.0.0.1:{port}");
    c.ok(post(port, "/api/recover", &request, &base).0 == 400 && has_session(&worker), "duplicate protection and helper survive dashboard restart");
    c.ok(std::fs::read_to_string(&session_file).unwrap() == source, "HTTP and dashboard restarts never changed target history");
    drop(web);
    let _ = env.tmux(&["kill-session", "-t", &format!("={worker}")]);
    std::thread::sleep(Duration::from_millis(100));
    c.finish();
}

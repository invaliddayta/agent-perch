//! The boss's `end` with close_tmux on a busy worker: its pi gets the end, then SIGHUP when the
//! tmux session closes 4 s later. It must read as ended (stopped), never dead, and the boss gets no
//! "[w failed]" wake (bug of 25 Nov). A worker that dies on its own after finishing all milestones
//! is reported with "end it"; `end` on that dead worker moves it to stopped.
mod common;

use common::fake_model::{FakeModel, default_brain};
use common::{TestEnv, http_get, inbox, msg};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::store::{live_status, read_status, send_msg};
use perch_types::{ModelChoice, MsgKind, Role, State};
use serde_json::json;
use std::time::Duration;

fn opts(env: &TestEnv, name: &str, prompt: &str) -> LaunchOptions {
    LaunchOptions {
        name: name.into(),
        role: Role::Worker,
        choice: ModelChoice { model: "fake/m".into(), thinking: "off".into() },
        start_dir: env.root.to_string_lossy().into_owned(),
        prompt: Some(prompt.into()),
        session_file: None,
        identity: None,
        routine: false,
    }
}

fn boss_errors_from(paths: &perch_core::paths::Paths, name: &str) -> Vec<String> {
    inbox(paths, "boss")
        .into_iter()
        .filter(|m| m["kind"] == "error" && m["from"] == name)
        .map(|m| m["text"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn end_with_close_tmux_is_ended_not_dead() {
    let env = TestEnv::new("e2e-end");
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let web = env.web_with(&[("PERCH_SCOPE_GRACE_S", "1")]);
    let port = web.port().expect("perch web up");

    // 1. Busy worker, ended the way the boss's `end(close_tmux)` does it (end message, tmux closed
    //    4 s later), without the boss's intent file: the worker's own handling must hold.
    // It leaves a process behind in its scope (as agent-browser or an ssh master would).
    let bg = env.root.join("bg.pid");
    let run = format!("RUN: setsid sleep 300 </dev/null >/dev/null 2>&1 & echo $! > {}; sleep 60", bg.display());
    assert!(launch(&paths, &opts(&env, "busy", &run)).ok);
    let st = env.until("busy in bash", 60, || {
        live_status(&paths, "busy").filter(|s| s.tool.as_ref().is_some_and(|t| t.name == "bash"))
    });
    send_msg(&paths, "busy", msg("boss", MsgKind::End, "")).unwrap();
    std::thread::sleep(Duration::from_secs(4));
    env.tmux(&["kill-session", "-t", st.tmux.as_deref().unwrap_or("busy")]);
    env.until("busy's pi gone", 30, || (!common::pid_alive(st.pid)).then_some(()));
    // Give the web server's dead check (every few seconds) time to run.
    std::thread::sleep(Duration::from_secs(6));
    let end = read_status(&paths, "busy").unwrap();
    assert_eq!(end.state, State::Stopped, "ended, not dead: {end:?}");
    assert!(end.signal.is_none(), "no signal recorded after an intended end: {:?}", end.signal);
    assert!(boss_errors_from(&paths, "busy").is_empty(), "no failure wake: {:?}", boss_errors_from(&paths, "busy"));
    let events = common::read_jsonl(&paths.events("busy"));
    assert!(!events.iter().any(|e| e["state"] == "dead"), "never dead: {events:?}");
    // After the grace period perch stops its scope, and the leftover with it.
    let left: u32 = std::fs::read_to_string(&bg).unwrap().trim().parse().unwrap();
    if std::fs::read_to_string(paths.scopes("busy")).is_ok_and(|u| !u.trim().is_empty()) || !common::pid_alive(left) {
        env.until("leftover stopped with its scope", 30, || (!common::pid_alive(left)).then_some(()));
        env.until("scope list cleared", 10, || (!paths.scopes("busy").exists()).then_some(()));
    } else {
        eprintln!("no systemd user scopes here: scope stop not checked");
        let _ = std::process::Command::new("kill").arg(left.to_string()).status();
    }

    // 2. Finished worker that dies unexpectedly: the boss is told to end it.
    let report = "TOOL: report {\"headline\": \"all set\", \"milestones\": [\"a\"], \"completed\": 1}";
    assert!(launch(&paths, &opts(&env, "fin", report)).ok);
    let fin = env.until("fin idle", 60, || {
        live_status(&paths, "fin").filter(|s| s.state == State::Idle && s.completed == 1)
    });
    assert!(std::process::Command::new("kill").args(["-KILL", &fin.pid.to_string()]).status().unwrap().success());
    let told = env.until("boss told", 30, || boss_errors_from(&paths, "fin").into_iter().next());
    assert!(told.contains("Its work was finished: end it (no resume needed)"), "{told}");
    assert_eq!(read_status(&paths, "fin").unwrap().state, State::Dead);

    // `end` on the dead worker, as the boss tool does it.
    perch_core::dead::record_end_intent(&paths, "fin", perch_core::fs_util::now_ms());
    send_msg(&paths, "fin", msg("boss", MsgKind::End, "")).unwrap();
    env.until("fin ended", 30, || read_status(&paths, "fin").filter(|s| s.state == State::Stopped));
    let snap = http_get(port, "/api/state").unwrap();
    let card = snap["workers"].as_array().and_then(|w| w.iter().find(|w| w["name"] == "fin")).cloned().unwrap_or_default();
    assert_eq!(card["state"], "stopped", "dashboard shows fin ended: {card}");

    // 3. An end sent to the already-ended worker (as the boss did before "already ended") is
    //    for the old run: a resume drops it and the worker stays up.
    send_msg(&paths, "fin", msg("boss", MsgKind::End, "")).unwrap();
    let old = read_status(&paths, "fin").unwrap().pid;
    let r = perch_core::launch::resume(&paths, "fin");
    assert!(r.ok, "resume: {:?}", r.error);
    let back = env.until("fin back", 60, || {
        live_status(&paths, "fin").filter(|s| s.pid != old && common::pid_alive(s.pid) && s.state != State::Stopped)
    });
    std::thread::sleep(Duration::from_secs(4));
    let now = read_status(&paths, "fin").unwrap();
    assert!(now.state != State::Stopped && common::pid_alive(back.pid), "resumed worker stays up: {:?}", now.state);
    let log = common::read_jsonl(&paths.inbox_log("fin"));
    assert!(log.iter().any(|r| r["state"] == "dropped"), "the stale end got a receipt");

    // 4. Resume long after an end (bug of 25 Nov): until the new pi writes its status, the worker
    //    still reads as ended for good, and the scope sweep stopped the NEW run's scope. A pi that
    //    takes 8 s to start (several sweeps) must come up all the same.
    if !std::fs::read_to_string(paths.scopes("fin")).is_ok_and(|u| !u.trim().is_empty()) {
        eprintln!("no systemd user scopes here: resume race not checked");
        return;
    }
    let path = env.var("PATH").unwrap_or_default().to_string();
    let out = std::process::Command::new("sh").args(["-c", "command -v pi"]).env("PATH", &path).output().unwrap();
    let real_pi = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let slow = env.root.join("bin/pi");
    std::fs::write(&slow, format!("#!/bin/sh\nsleep 8\nexec '{real_pi}' \"$@\"\n")).unwrap();
    std::fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let busy_old = read_status(&paths, "busy").unwrap();
    assert_eq!(busy_old.state, State::Stopped);
    let r = perch_core::launch::resume(&paths, "busy");
    assert!(r.ok, "resume: {:?}", r.error);
    let back = env.until("busy back after a slow start", 60, || {
        live_status(&paths, "busy").filter(|s| s.pid != busy_old.pid && common::pid_alive(s.pid) && s.state != State::Stopped)
    });
    let _ = std::fs::remove_file(&slow);
    let units = std::fs::read_to_string(paths.scopes("busy")).unwrap_or_default();
    assert!(!units.trim().is_empty(), "the new run's scope is still listed");
    std::thread::sleep(Duration::from_secs(4));
    assert!(common::pid_alive(back.pid), "resumed worker stays up");
}

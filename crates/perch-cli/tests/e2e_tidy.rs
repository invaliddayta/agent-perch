//! Port of TS `test/tidy.ts`: workers that never got going are removed, ended ones move to the
//! archive after a day, workers that died mid-work stay; the boss's worker list; ending a dead
//! worker; a dead node worker; the dashboard (archived flags, timeline, its own tidy loop, resume of
//! an archived worker). Fake agents and an inert pi, no model calls. (The tidy rules alone are also
//! the unit test `perch-core::tidy::tests::tidy_all_ten_scenarios`.)
mod common;

use common::{msg, Checks, TestEnv};
use perch_core::dead::mark_dead;
use perch_core::store::{is_archived, live_status, message_files, open_questions, read_status, send_msg};
use perch_types::MsgKind;
use serde_json::{json, Value};
use std::time::Duration;

const H: u64 = 3_600_000;

#[test]
fn tidy_archive_and_dashboard() {
    let env = TestEnv::new("e2e-tidy");
    env.apply_to_process();
    // SAFETY: single-test binary, before other threads.
    unsafe {
        std::env::remove_var("PERCH_ARCHIVE_HOURS");
        std::env::remove_var("PERCH_BOSS_ARCHIVE_HOURS");
        std::env::remove_var("PERCH_STILLBORN_MIN");
    }
    let paths = env.paths();
    let root = env.root.clone();
    // A pid that is gone (a finished process), and a live "pi" (a sleep) started just now.
    let mut t = std::process::Command::new("true").spawn().unwrap();
    let gone = t.id();
    t.wait().unwrap();
    let sleeper = std::process::Command::new("sleep").arg("600").spawn().unwrap();
    let live = sleeper.id();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _sleeper = Kill(sleeper);
    let t0 = perch_core::fs_util::now_ms();

    // A worker with a session of `calls` tool calls (`edits` among them).
    let agent = |name: &str, over: Value, calls: usize, edits: usize| {
        let file = paths.session_dir(name).join("s.jsonl");
        let mut lines = vec![json!({ "type": "session", "version": 3, "id": name, "cwd": root })];
        for i in 0..calls {
            lines.push(json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "toolCall", "name": if i < edits { "edit" } else { "bash" }, "arguments": {} }] } }));
        }
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let mut s = json!({ "name": name, "role": if name == "boss" { "boss" } else { "worker" }, "state": "working", "headline": "",
            "milestones": ["a", "b"], "completed": 0, "started": t0 - 60_000, "updated": t0 - 60_000, "heartbeat": t0 - 60_000, "pid": gone, "tmux": name,
            "model": "test/model", "cost": 0.04, "tokens": 1000, "activity": [], "activityAt": t0, "pending": [], "sessionFile": file });
        for (k, v) in over.as_object().unwrap() {
            s[k] = v.clone();
        }
        std::fs::write(paths.status(name), s.to_string()).unwrap();
        std::fs::write(paths.brief(name), format!("# {name}\nDo the {name} thing.\n")).unwrap();
        std::fs::write(paths.run_script(name), "#!/bin/bash\n").unwrap();
        // Written at spawn, before it went.
        set_mtime(&paths.run_script(name), s["started"].as_u64().unwrap());
    };
    let mut c = Checks::default();

    agent("boss", json!({ "pid": live, "started": t0, "heartbeat": t0, "state": "idle" }), 0, 0);
    // 1. died at startup, and a worker with the same name stem replaced it: removed at once
    agent("alpha", json!({}), 1, 0);
    agent("alpha2", json!({ "pid": live, "started": t0, "heartbeat": t0 }), 3, 0);
    // 2. died at startup, nothing replaced it: stays 10 minutes, then removed
    agent("beta", json!({}), 2, 0);
    // 3. died mid-work (edits, $2.40): stays, never removed
    agent("gamma", json!({ "cost": 2.4 }), 12, 3);
    // 3b. died with a milestone done but few calls: stays
    agent("gamma2", json!({ "completed": 1 }), 2, 0);
    // 4. ended 30 h ago: archived
    agent("delta", json!({ "state": "stopped", "completed": 2, "cost": 7, "updated": t0 - 30 * H }), 40, 8);
    // 5. ended 30 h ago with an open question to the user: stays in view
    agent("epsilon", json!({ "state": "stopped", "completed": 2, "cost": 3, "updated": t0 - 30 * H }), 30, 2);
    std::fs::create_dir_all(paths.questions()).unwrap();
    std::fs::write(paths.question("q1"), json!({ "id": "q1", "ts": t0, "worker": "epsilon", "question": "Keep it?" }).to_string()).unwrap();
    // 6. ended 2 h ago: in view (Ended)
    agent("zeta", json!({ "state": "stopped", "completed": 2, "cost": 3, "updated": t0 - 2 * H }), 30, 2);
    // 7. ended right after spawn, its terminal closed before pi handled the end: stopped, not dead
    agent("eta", json!({}), 0, 0);
    send_msg(&paths, "eta", msg("boss", MsgKind::End, "")).unwrap();
    // 8. died at startup but resumed since (run.sh newer than its status): not removed
    agent("theta", json!({ "state": "dead", "updated": t0 - 20 * 60_000 }), 0, 0);
    set_mtime(&paths.run_script("theta"), t0);
    // 9. an adopted pi (its conversation lives elsewhere): never removed
    agent("iota", json!({ "sessionFile": root.join("elsewhere.jsonl") }), 0, 0);
    // 10. ended long ago without doing anything: removed (no need to keep it a day)
    agent("kappa", json!({ "state": "stopped", "started": t0 - 31 * H, "updated": t0 - 30 * H, "cost": 0.1 }), 1, 0);

    let names: Vec<String> = ["alpha", "alpha2", "beta", "gamma", "gamma2", "eta", "theta", "iota"].iter().map(|s| s.to_string()).collect();
    let mut died: Vec<String> = mark_dead(&paths, |_| false, &names).into_iter().map(|d| d.name).collect();
    died.sort();
    c.ok(died == ["alpha", "beta", "gamma", "gamma2", "iota"], format!("markDead: dead are {died:?}"));
    c.ok(
        read_status(&paths, "eta").map(|s| s.state) == Some(perch_types::State::Stopped) && message_files(&paths.inbox("eta")).is_empty(),
        "an ended worker whose tmux closed before pi took the end reads as stopped, not dead (end message cleared)",
    );

    let now1 = perch_core::tidy::tidy_stillborn(&paths, None);
    let mut removed: Vec<&str> = now1.iter().map(|r| r.name.as_str()).collect();
    removed.sort();
    c.ok(removed == ["alpha", "kappa"], format!("removed at once: {removed:?} (alpha replaced by alpha2; kappa ended a day ago)"));
    let alpha = now1.iter().find(|r| r.name == "alpha");
    c.ok(
        alpha.is_some_and(|a| a.replaced_by.as_deref() == Some("alpha2") && a.notice.starts_with("Removed worker alpha: it died at startup") && a.notice.contains("alpha2 replaced it")),
        "notice names the replacement",
    );
    c.ok(!paths.agent("alpha").exists() && !paths.agent("kappa").exists(), "their folders (status, brief, session) are gone");
    c.ok(paths.agent("beta").exists() && paths.agent("eta").exists(), "unreplaced ones wait (beta dead, eta ended)");
    let mut aged: Vec<String> = perch_core::tidy::tidy_stillborn(&paths, Some(perch_core::fs_util::now_ms() + 11 * 60_000)).into_iter().map(|r| r.name).collect();
    aged.sort();
    c.ok(aged == ["beta", "eta"], format!("after 10 min: {aged:?} removed"));
    c.ok(paths.agent("gamma").exists() && live_status(&paths, "gamma").map(|s| s.state) == Some(perch_types::State::Dead), "dead mid-work (edits, $2.40) stays, shown dead");
    c.ok(paths.agent("gamma2").exists(), "dead with a milestone done stays");
    c.ok(paths.agent("theta").exists(), "resumed since it died: not removed");
    c.ok(paths.agent("iota").exists(), "adopted session: not removed");

    // Archive: the boss's list.
    let now = perch_core::fs_util::now_ms();
    let table = perch_bridge::boss::worker_table(&paths, false, now);
    c.ok(!table.contains("- delta:") && !table.contains("- zeta:") && table.contains("+2 workers ended over 1 h ago, archived"), format!("boss list (PERCH_BOSS_ARCHIVE_HOURS, default 1): delta (ended 30 h ago) and zeta (2 h ago) archived, counted in one line:\n{table}"));
    c.ok(table.contains("- epsilon:") && table.contains("- gamma:"), "boss list keeps epsilon (open question) and gamma (dead mid-work)");
    let section = perch_bridge::boss::boss_workers_section(&paths, now);
    c.ok(section.contains("- epsilon:") && !section.contains("- zeta:") && !section.contains("updated ") && !section.contains('$'), format!("the boss prompt's table has no ages or cost:\n{section}"));
    c.ok(section == perch_bridge::boss::boss_workers_section(&paths, now + 5 * 60_000), "and reads the same five minutes later");
    c.ok(perch_bridge::boss::worker_table(&paths, true, now).contains("- delta:"), "workers with all lists archived ones");
    c.ok(live_status(&paths, "delta").map(|s| s.state) == Some(perch_types::State::Stopped), "archived worker still found by name");

    // End a worker already marked dead, without discarding other pending messages.
    let end = send_msg(&paths, "gamma", msg("boss", MsgKind::End, "")).unwrap();
    let later = send_msg(&paths, "gamma", msg("boss", MsgKind::Message, "keep for a resume")).unwrap();
    c.ok(mark_dead(&paths, |_| false, &["gamma".into()]).is_empty(), "ending the dead worker emits no death notice");
    let ended = read_status(&paths, "gamma").unwrap();
    c.ok(ended.state == perch_types::State::Stopped && ended.error.is_none() && ended.updated >= end.ts, "end clears an already-dead worker's error");
    c.ok(is_archived(&ended, &open_questions(&paths), ended.updated + 25 * H), "an ended dead worker archives normally");
    c.ok(message_files(&paths.inbox("gamma")) == [format!("{}-{}.json", later.ts, later.id)], "only the end is consumed");
    // An unreachable node with confirmed death shows the result while keeping its end queued.
    agent("remote-gone", json!({ "state": "dead", "error": "gone" }), 12, 3);
    std::fs::write(paths.agent_node("remote-gone"), json!({ "node": "disconnected" }).to_string()).unwrap();
    let queued = send_msg(&paths, "remote-gone", msg("boss", MsgKind::End, "")).unwrap();
    let rg = live_status(&paths, "remote-gone");
    c.ok(rg.as_ref().is_some_and(|s| s.state == perch_types::State::Stopped && s.error.is_none()), format!("a confirmed dead node worker shows stopped before reconnect: {rg:?}"));
    c.ok(message_files(&paths.inbox("remote-gone")) == [format!("{}-{}.json", queued.ts, queued.id)], "end stays queued on this side for the node");

    // The dashboard: archived flags, the timeline, its own tidy loop, resume of an archived worker.
    std::fs::write(root.join("bin/pi"), "#!/usr/bin/env bash\nsleep 120\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root.join("bin/pi"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let web = env.web();
    let port = web.port().unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()));
    let st = common::http_get(port, "/api/state").unwrap();
    assert_eq!(st["home"].as_str(), Some(&*env.home.to_string_lossy()), "the dashboard is ours");
    let w = |n: &str| st["workers"].as_array().unwrap().iter().find(|x| x["name"] == n).cloned().unwrap_or(Value::Null);
    let arch = |n: &str| w(n)["archived"] == true;
    c.ok(arch("delta") && !arch("epsilon") && !arch("zeta") && !arch("gamma"), "/api/state: only delta archived");
    c.ok(st["timeline"].get("delta").is_none() && st["timeline"].get("zeta").is_some(), "archived workers have no timeline lane");

    // A worker dies at startup while the dashboard runs, and its replacement is up: gone within a few seconds.
    agent("lambda", json!({}), 0, 0);
    let now = perch_core::fs_util::now_ms();
    agent("lambda-2", json!({ "pid": live, "started": now, "heartbeat": now }), 2, 0);
    for _ in 0..80 {
        if !paths.agent("lambda").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    c.ok(!paths.agent("lambda").exists(), "dashboard removed lambda (died at startup, replaced by lambda-2)");
    let chat = common::read_jsonl(&paths.chat());
    let text = |l: &Value| l["text"].as_str().unwrap_or("").to_string();
    c.ok(
        chat.iter().any(|l| text(l).starts_with("removed lambda: died at startup, replaced by lambda-2")) && !chat.iter().any(|l| text(l).starts_with("lambda died")),
        format!("chat: one 'removed' line, no 'died' line: {chat:?}"),
    );
    let mail: Vec<String> = common::inbox(&paths, "boss").iter().map(|m| format!("{}: {}", m["kind"].as_str().unwrap_or(""), m["text"].as_str().unwrap_or(""))).collect();
    c.ok(
        mail.iter().any(|t| t.starts_with("notice: Removed worker lambda")) && !mail.iter().any(|t| t.starts_with("error: ") && t.contains("lambda")),
        format!("boss gets one [perch] notice, no death notice: {mail:?}"),
    );

    let base = format!("http://127.0.0.1:{port}");
    let (code, _, body) = common::http_raw(port, "POST", "/api/resume", &[("origin", &base), ("content-type", "application/json")], br#"{"name":"delta"}"#).unwrap();
    c.ok(code == 200, format!("Resume works for an archived worker ({code} {})", String::from_utf8_lossy(&body)));
    env.until("delta's tmux session", 10, || env.tmux(&["has-session", "-t", "=delta"]).status.success().then_some(()));
    drop(web);
    c.finish();
}

fn set_mtime(path: &std::path::Path, ms: u64) {
    let t = std::time::UNIX_EPOCH + Duration::from_millis(ms);
    std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
}

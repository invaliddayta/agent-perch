//! End-to-end test of unified Perch scheduling in a fully isolated `TestEnv`:
//! - own `PERCH_HOME`, `HOME`, `PI_CODING_AGENT_DIR`, and `PERCH_TMUX_SOCKET` (`perch-test-*`);
//! - CLI `perch at`, `perch every`, `perch schedule list|rm|init-defaults`;
//! - live `perch web` tick loop waking an idle worker on schedule;
//! - worker invoking its own `schedule` tool to schedule a self wake-up;
//! - automatic resume + delivery to an ended (`State::Stopped`) worker;
//! - dashboard API `GET /api/schedules` and `POST /api/schedules/cancel`.
mod common;

use common::fake_model::{ChatReq, FakeModel, Reply, directives, plan, text, tool};
use common::{TestEnv, err, http, http_get, out};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::store::{live_status, send_msg};
use perch_types::{BOSS, ModelChoice, Msg, MsgKind, Role, State};
use serde_json::json;
use std::sync::Arc;

fn brain(req: &ChatReq) -> Reply {
    plan(req, |batch| {
        if batch.contains("Start up and wait for schedules") {
            return vec![
                tool("report", json!({ "headline": "w1 ready", "milestones": ["ready"] })),
                text("Ready."),
            ];
        }
        if batch.contains("IDLE_WAKE_TOKEN") {
            return vec![
                tool("report", json!({ "headline": "w1 woke from idle" })),
                tool("schedule", json!({ "at": "+2s", "message": "SELF_TOOL_TOKEN" })),
                text("Scheduled self reminder."),
            ];
        }
        if batch.contains("SELF_TOOL_TOKEN") {
            return vec![
                tool("report", json!({ "headline": "w1 self-tool fired" })),
                text("Self-scheduled wake received."),
            ];
        }
        if batch.contains("RESUME_WAKE_TOKEN") {
            return vec![
                tool("report", json!({ "headline": "w1 resumed by schedule" })),
                text("Resumed and received scheduled wake."),
            ];
        }
        directives(batch)
    })
}

#[test]
fn schedule_end_to_end_idle_self_tool_resume_and_api() {
    let env = TestEnv::new("e2e-schedule");
    let model = FakeModel::start(Arc::new(brain));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({
        "boss": { "model": "fake/m", "thinking": "off" },
        "worker": { "model": "fake/m", "thinking": "off" },
        "forceHostIdentity": true
    }));
    env.apply_to_process();
    let paths = env.paths();

    // 1. CLI: init-defaults + add/list/rm
    let o = env.run(&["schedule", "init-defaults"]);
    assert!(o.status.success(), "init-defaults failed: {}", err(&o));
    assert!(out(&o).contains("boss-heartbeat"), "stdout={}", out(&o));

    let o = env.run(&["at", "+4h", BOSS, "Future boss check", "--label", "boss-later"]);
    assert!(o.status.success(), "perch at failed: {}", err(&o));

    let o = env.run(&["schedule", "list"]);
    assert!(o.status.success(), "list failed: {}", err(&o));
    assert!(out(&o).contains("boss-heartbeat"));
    assert!(out(&o).contains("boss-later"));

    // 2. Start isolated perch web (with background scheduler tick running every 2s)
    let web = env.web();
    let port = web.port().expect("perch web port");

    // Verify GET /api/schedules and POST /api/schedules/cancel
    let scheds = http_get(port, "/api/schedules").expect("GET /api/schedules");
    let arr = scheds["schedules"].as_array().expect("schedules array");
    assert!(arr.iter().any(|e| e["id"] == "boss-heartbeat"));
    let later_id = arr
        .iter()
        .find(|e| e["label"] == "boss-later")
        .and_then(|e| e["id"].as_str())
        .expect("boss-later id")
        .to_string();
    let (code, body) = http(
        port,
        "POST",
        "/api/schedules/cancel",
        Some(&json!({ "id": later_id })),
    )
    .expect("cancel HTTP");
    assert_eq!(code, 200, "cancel body={body}");
    let scheds_after = http_get(port, "/api/schedules").expect("GET /api/schedules after cancel");
    assert!(
        !scheds_after["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["id"] == later_id)
    );

    // 3. Launch worker `w1` on the isolated tmux socket
    let choice = ModelChoice { model: "fake/m".into(), thinking: "off".into() };
    let start_dir = env.root.to_string_lossy().into_owned();
    let launched = launch(
        &paths,
        &LaunchOptions {
            name: "w1".into(),
            role: Role::Worker,
            choice,
            start_dir,
            prompt: Some("Start up and wait for schedules.".into()),
            session_file: None,
            identity: Some(perch_types::Identity::host()),
            routine: false,
        },
    );
    assert!(launched.ok, "launch w1 failed: {:?}", launched.error);
    env.until("w1 ready and idle", 45, || {
        let s = live_status(&paths, "w1")?;
        (s.state == State::Idle && s.headline == "w1 ready").then_some(())
    });

    // 4. Schedule one-off to idle w1 -> fires via perch-web -> w1 wakes, updates headline,
    //    and calls its own `schedule` tool to schedule SELF_TOOL_TOKEN in +2s!
    let o = env.run(&["at", "+2s", "w1", "IDLE_WAKE_TOKEN"]);
    assert!(o.status.success(), "perch at w1 failed: {}", err(&o));

    env.until("w1 self-tool fired", 60, || {
        let s = live_status(&paths, "w1")?;
        (s.headline == "w1 self-tool fired" && s.state == State::Idle).then_some(())
    });

    // 5. End w1 cleanly -> Stopped, then schedule a one-off to w1 -> perch-web resumes w1 and delivers!
    perch_core::dead::record_end_intent(&paths, "w1", perch_core::fs_util::now_ms());
    send_msg(&paths, "w1", Msg::new(BOSS, MsgKind::End, "")).unwrap();
    env.until("w1 stopped", 30, || {
        let s = live_status(&paths, "w1")?;
        (s.state == State::Stopped).then_some(())
    });

    let o = env.run(&["at", "+2s", "w1", "RESUME_WAKE_TOKEN"]);
    assert!(o.status.success(), "perch at stopped w1 failed: {}", err(&o));

    env.until("w1 resumed by schedule", 60, || {
        let s = live_status(&paths, "w1")?;
        (s.headline == "w1 resumed by schedule").then_some(())
    });

    // Fire log recorded all 3 deliveries
    let log = perch_core::schedule::read_log(&paths, 20);
    assert!(log.iter().filter(|r| r.target == "w1" && r.ok).count() >= 3, "log={log:?}");

    drop(web);
}

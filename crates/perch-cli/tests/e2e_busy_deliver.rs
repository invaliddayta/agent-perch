//! Two deliveries in one tick to an idle pi (bug of 25 Nov): after a resume of a dead worker, the
//! recovery note and a waiting boss message were handed over together. pi starts a run only after
//! a prompt's async preflight, so both started one; the second threw "Agent is already processing
//! a prompt" (lost), its failed start emitted an agent_settled in the middle of the first run, and
//! from then on pi read idle while busy: perch reported the worker stopped (noProgress 1..4) and
//! dropped the boss message after 3 tries. Now both land, the worker reads working throughout, and
//! the boss hears of no stop until the run really ends.
mod common;

use common::fake_model::{FakeModel, default_brain};
use common::{TestEnv, inbox, msg, session_user_texts};
use perch_core::launch::{LaunchOptions, launch, resume};
use perch_core::store::{live_status, read_status, send_msg};
use perch_types::{ModelChoice, MsgKind, Role, State};
use serde_json::json;
use std::time::{Duration, Instant};

#[test]
fn recovery_note_and_boss_message_both_land_without_a_false_stop() {
    let env = TestEnv::new("e2e-busy-deliver");
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let _web = env.web(); // marks the killed pi dead

    let o = LaunchOptions {
        name: "w".into(),
        role: Role::Worker,
        choice: ModelChoice { model: "fake/m".into(), thinking: "off".into() },
        start_dir: env.root.to_string_lossy().into_owned(),
        prompt: Some("SAY: ready".into()),
        session_file: None,
        identity: None,
        routine: false,
    };
    assert!(launch(&paths, &o).ok);
    let first = env.until("w idle", 60, || live_status(&paths, "w").filter(|s| s.state == State::Idle && s.pid > 0));
    assert!(std::process::Command::new("kill").args(["-KILL", &first.pid.to_string()]).status().unwrap().success());
    env.until("w dead", 30, || read_status(&paths, "w").filter(|s| s.state == State::Dead));
    let settled_before = settled_from_w(&paths);

    // The boss message waits in the inbox; the resumed pi gets it and the recovery note at once.
    send_msg(&paths, "w", msg("boss", MsgKind::Message, "RUN: sleep 12")).unwrap();
    assert!(resume(&paths, "w").ok);
    let s = env.until("both messages in the session", 60, || {
        let s = live_status(&paths, "w").filter(|s| s.pid != first.pid)?;
        let texts = session_user_texts(s.session_file.as_deref());
        let boss = texts.iter().any(|t| t.starts_with("[boss] RUN: sleep 12"));
        let note = texts.iter().any(|t| t.starts_with("[perch] Your previous pi died"));
        (boss && note).then_some(s)
    });
    // While the sleep runs: working, no stop told to the boss, nothing dropped.
    let end = Instant::now() + Duration::from_secs(6);
    while Instant::now() < end {
        let st = read_status(&paths, "w").unwrap();
        assert_eq!(st.state, State::Working, "busy worker reads working");
        assert_eq!(settled_from_w(&paths), settled_before, "no stop while it runs");
        std::thread::sleep(Duration::from_millis(500));
    }
    let pane = env.pane(s.tmux.as_deref().unwrap_or("w"));
    assert!(!pane.contains("already processing"), "pi refused a prompt:\n{pane}");
    let log = common::read_jsonl(&paths.inbox_log("w"));
    assert!(!log.iter().any(|r| r["state"] == "dropped"), "nothing dropped: {log:?}");
    // The run ends: now one stop.
    env.until("one stop after the run", 60, || (settled_from_w(&paths) == settled_before + 1).then_some(()));
}

fn settled_from_w(paths: &perch_core::paths::Paths) -> usize {
    inbox(paths, "boss").iter().filter(|m| m["kind"] == "settled" && m["from"] == "w").count()
}

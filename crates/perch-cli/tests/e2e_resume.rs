//! A worker whose pi is killed mid-command comes back with `perch`'s resume in the same tmux
//! pane and conversation, and a message taken before the crash lands exactly once.
mod common;

use common::fake_model::{FakeModel, default_brain};
use common::{TestEnv, msg, session_user_texts};
use perch_core::launch::{LaunchOptions, launch, resume};
use perch_core::store::{live_status, read_status, send_msg};
use perch_types::{ModelChoice, MsgKind, Role, State};
use serde_json::json;

#[test]
fn resume_after_kill() {
    let env = TestEnv::new("e2e-resume");
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let o = LaunchOptions {
        name: "w".into(),
        role: Role::Worker,
        choice: ModelChoice {
            model: "fake/m".into(),
            thinking: String::new(),
        },
        start_dir: env.root.to_string_lossy().into_owned(),
        prompt: Some("RUN: sleep 60".into()),
        session_file: None,
        identity: None,
        routine: false,
    };
    assert!(launch(&paths, &o).ok);
    let busy = env.until("busy", 60, || {
        live_status(&paths, "w").filter(|s| s.tool.as_ref().is_some_and(|t| t.name == "bash"))
    });
    let m = send_msg(&paths, "w", msg("boss", MsgKind::Message, "after crash")).unwrap();
    env.until("picked", 30, || {
        perch_core::store::mailbox(&paths, "w")
            .first()
            .filter(|x| x.state == "picked")
            .cloned()
    });
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &busy.pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    env.until("dead", 20, || {
        live_status(&paths, "w").filter(|s| s.state == State::Dead)
    });
    let r = resume(&paths, "w");
    assert!(r.ok, "resume: {:?}", r.error);
    env.until("landed after resume", 60, || {
        let sf = read_status(&paths, "w").and_then(|s| s.session_file);
        session_user_texts(sf.as_deref())
            .iter()
            .any(|t| t.contains("after crash"))
            .then_some(())
    });
    let s = env.until("idle after resume", 30, || {
        live_status(&paths, "w").filter(|s| s.state == State::Idle && s.pid != busy.pid)
    });
    let sf = s.session_file.clone();
    assert_eq!(
        session_user_texts(sf.as_deref())
            .iter()
            .filter(|t| t.contains("after crash"))
            .count(),
        1
    );
    let receipts = common::read_jsonl(&paths.inbox_log("w"));
    assert!(
        receipts
            .iter()
            .any(|x| x["id"] == m.id.as_str() && x["state"] == "again"),
        "inbox.log notes the redelivery"
    );
}

//! Port of TS `test/e2e-oom.ts` parts 2-3: a worker whose pi dies is shown as dead (with the
//! reason) by `perch web`, reported to the boss, and comes back with `POST /api/resume`, told in
//! its own conversation what happened. Dead marking runs in the web server.
mod common;

use common::fake_model::{FakeModel, default_brain};
use common::{TestEnv, http, http_get, inbox, session_user_texts};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::store::{live_status, read_status};
use perch_types::{ModelChoice, Role, State};
use serde_json::json;

#[test]
fn dead_pi_is_marked_told_and_resumed() {
    let env = TestEnv::new("e2e-dead");
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let o = LaunchOptions {
        name: "hog".into(),
        role: Role::Worker,
        choice: ModelChoice {
            model: "fake/m".into(),
            thinking: "off".into(),
        },
        start_dir: env.root.to_string_lossy().into_owned(),
        prompt: Some("TOOL: report {\"headline\": \"up\", \"milestones\": [\"a\"]}".into()),
        session_file: None,
        identity: None,
        routine: false,
    };
    assert!(launch(&paths, &o).ok);
    let pid = env.until("hog idle", 60, || {
        live_status(&paths, "hog")
            .filter(|s| s.state == State::Idle && s.headline == "up")
            .map(|s| s.pid)
    });
    let web = env.web();
    let port = web.port().expect("perch web up");

    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let dead = env.until("marked dead", 30, || {
        read_status(&paths, "hog").filter(|s| s.state == State::Dead)
    });
    assert!(
        dead.error.as_deref().is_some_and(|e| !e.is_empty()),
        "dead with a reason: {:?}",
        dead.error
    );
    let told = env.until("boss told", 20, || {
        inbox(&paths, "boss")
            .into_iter()
            .find(|m| m["kind"] == "error" && m["from"] == "hog")
    });
    assert!(!told["text"].as_str().unwrap_or("").is_empty());
    let st = http_get(port, "/api/state").unwrap();
    let card = st["workers"]
        .as_array()
        .and_then(|w| w.iter().find(|w| w["name"] == "hog"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(card["state"], "dead", "dashboard shows hog dead");

    let (code, res) =
        http(port, "POST", "/api/resume", Some(&json!({ "name": "hog" }))).expect("resume request");
    assert!(code == 200 && res["ok"] == true, "resume: {code} {res}");
    env.until("hog back", 60, || {
        live_status(&paths, "hog")
            .filter(|s| s.pid != pid && common::pid_alive(s.pid) && s.state != State::Dead)
    });
    env.until("restart note delivered", 60, || {
        let sf = read_status(&paths, "hog").and_then(|s| s.session_file);
        session_user_texts(sf.as_deref())
            .iter()
            .any(|t| t.starts_with("[perch] Your previous pi died"))
            .then_some(())
    });
}

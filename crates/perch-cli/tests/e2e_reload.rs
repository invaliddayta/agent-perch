//! Port of TS `test/e2e-reload.ts`: `/reload` keeps an agent's role. A worker reloads and is still
//! the worker; a pi whose role was lost by an older perch's reload (dormant, but its status file
//! has its pid) gets it back. No model turns needed.
mod common;

use common::TestEnv;
use common::fake_model::{FakeModel, default_brain};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::store::{live_status, presences, read_status};
use perch_types::{ModelChoice, Role, State};
use serde_json::json;
use std::time::Duration;

#[test]
fn reload_keeps_the_role() {
    let env = TestEnv::new("e2e-reload");
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let reload = |session: &str| {
        env.tmux(&["send-keys", "-t", &format!("={session}:"), "-l", "/reload"]);
        env.tmux(&["send-keys", "-t", &format!("={session}:"), "Enter"]);
    };

    // 1. A worker started by perch reloads and is still the worker.
    let o = LaunchOptions {
        name: "rw".into(),
        role: Role::Worker,
        choice: ModelChoice {
            model: "fake/m".into(),
            thinking: "off".into(),
        },
        start_dir: env.root.to_string_lossy().into_owned(),
        prompt: None,
        session_file: None,
        identity: None,
        routine: false,
    };
    assert!(launch(&paths, &o).ok);
    let s0 = env.until("rw up", 60, || {
        live_status(&paths, "rw").filter(|s| s.pid > 0)
    });
    std::thread::sleep(Duration::from_secs(2));
    reload("rw");
    let s1 = env.until("rw back after reload", 60, || {
        read_status(&paths, "rw").filter(|s| s.started > s0.started && s.state != State::Stopped)
    });
    assert_eq!(s1.pid, s0.pid, "same process");
    assert!(
        !presences(&paths).iter().any(|x| x.pid == s0.pid),
        "it went dormant"
    );

    // 2. A dormant pi whose status file has its pid (role lost by an older reload) gets it back.
    let ext = common::repo_root().join("pi-ext/perch.ts");
    let cmd = format!(
        "cd {} && pi --model fake/m --thinking off --session-dir '{}' -e '{}'",
        env.root.display(),
        env.root.join("s").display(),
        ext.display()
    );
    assert!(
        env.tmux(&[
            "new-session",
            "-d",
            "-s",
            "plain",
            "-x",
            "160",
            "-y",
            "40",
            &cmd
        ])
        .status
        .success()
    );
    let pres = env.until("plain announces itself", 60, || {
        presences(&paths)
            .into_iter()
            .find(|x| x.tmux.as_deref() == Some("plain"))
    });
    let t = perch_core::fs_util::now_ms();
    let lost = json!({ "name": "lost", "role": "worker", "state": "stopped", "headline": "was a worker", "milestones": [], "completed": 0,
        "started": t, "updated": t, "heartbeat": t, "pid": pres.pid, "cost": 0, "tokens": 0, "activity": [], "activityAt": t, "pending": [] });
    std::fs::create_dir_all(paths.agent("lost")).unwrap();
    std::fs::write(paths.status("lost"), lost.to_string()).unwrap();
    reload("plain");
    let s2 = env.until("plain is worker 'lost' again", 60, || {
        read_status(&paths, "lost").filter(|s| s.started > t && s.state != State::Stopped)
    });
    assert_eq!(s2.pid, pres.pid, "same process");
}

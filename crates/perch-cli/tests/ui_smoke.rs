//! Integration smoke harness for the browser UI (not part of `run-tests.sh`): a fully isolated
//! perch on 127.0.0.1 for `scripts/ui-smoke.sh`, which drives it with agent-browser.
//!
//! Isolation (the TestEnv rules): its own root under /tmp, PERCH_HOME, HOME, PI_CODING_AGENT_DIR,
//! tmux socket (`tmux -L perch-test-<pid>-<n>`), a kernel-chosen port (never 4320/8787 or the
//! Tailscale address), TLS off, a loopback fake model (no provider, no credentials), usage URLs
//! on a closed loopback port, subagent/job roots pointing at fixtures, and no boss: three workers
//! only. Everything is removed on exit (TestEnv/Web/FakeModel drops).
//!
//! It writes `url=` and `root=` to `$PERCH_SMOKE_INFO`, then serves until `$root/stop` exists
//! (or 30 min pass).
mod common;

use common::TestEnv;
use common::fake_model::{FakeModel, default_brain};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::store::live_status;
use perch_types::{ModelChoice, Role};
use serde_json::json;
use std::time::{Duration, Instant};

#[test]
#[ignore = "harness for scripts/ui-smoke.sh"]
fn ui_smoke_server() {
    let Some(info) = std::env::var_os("PERCH_SMOKE_INFO") else { return };
    let env = TestEnv::new("ui-smoke");
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({ "worker": { "model": "fake/m", "thinking": "off" } }));
    env.apply_to_process();
    let paths = env.paths();

    // Background-work fixtures: alpha has one live subagent run and one running job, gamma one
    // GPU job in the queue. Units as systemd keeps them: dangling `invocation:` symlinks.
    let fx = env.root.join("fixtures");
    let (runs, jobs, units) = (fx.join("runs"), fx.join("jobs"), fx.join("units"));
    for d in [&runs.join("r1"), &jobs.join("a-1"), &units] {
        std::fs::create_dir_all(d).unwrap();
    }
    let alpha_sess = paths.session_dir("alpha");
    std::fs::write(
        runs.join("r1/status.json"),
        json!({ "runId": "r1", "state": "running", "mode": "single", "pid": std::process::id(),
                "sessionId": alpha_sess.join("x.jsonl") })
        .to_string(),
    )
    .unwrap();
    let t = perch_core::fs_util::now_ms() / 1000;
    std::fs::write(jobs.join("a-1/meta"), format!("name=mk2-route\nagent=alpha\nunit=job-alpha-1.service\nqueued={0}\nstate=running\nstarted={0}\n", t - 4020)).unwrap();
    std::fs::create_dir_all(jobs.join("g-1")).unwrap();
    std::fs::write(jobs.join("g-1/meta"), format!("name=train\nagent=gamma\nunit=job-gamma-1.service\ngpu=1\nqueued={}\nstate=queued\n", t - 300)).unwrap();
    for u in ["job-alpha-1.service", "job-gamma-1.service"] {
        std::os::unix::fs::symlink("0123456789abcdef0123456789abcdef", units.join(format!("invocation:{u}"))).unwrap();
    }

    let start = |name: &str, prompt: &str| {
        let o = LaunchOptions {
            name: name.into(),
            role: Role::Worker,
            choice: ModelChoice { model: "fake/m".into(), thinking: "off".into() },
            start_dir: env.root.to_string_lossy().into_owned(),
            prompt: Some(prompt.into()),
            session_file: None,
        identity: None,
        routine: false,
        };
        assert!(launch(&paths, &o).ok, "launch {name}");
    };
    start("alpha", r#"[boss] TOOL: report {"headline":"alpha ready: table + code","milestones":["one","two","three"],"completed":1}
SAY: **Alpha** is ready. A table:\n\n| a | b |\n|---|---|\n| 1 | `x` |"#);
    start("beta", "[boss] RUN: sleep 1800");
    start("gamma", r#"[boss] TOOL: report {"headline":"gamma waits for its GPU job"}
SAY: Waiting for the job."#);
    env.until("workers up", 60, || {
        (["alpha", "beta", "gamma"].iter().all(|n| live_status(&paths, n).is_some_and(|s| s.pid > 0)))
        .then_some(())
    });

    let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let dist = std::env::var("PERCH_WEB_DIST")
        .unwrap_or_else(|_| s(&common::repo_root().join("target/web-dist")));
    let closed = "http://127.0.0.1:9/";
    let web = env.web_with(&[
        ("PERCH_WEB_DIST", &dist),
        ("PERCH_SUBAGENT_RUNS", &s(&runs)),
        ("PERCH_JOB_STATE", &s(&jobs)),
        ("PERCH_JOB_UNITS", &s(&units)),
        ("PERCH_USAGE_CLAUDE_URL", closed),
        ("PERCH_USAGE_CHATGPT_URL", closed),
        ("PERCH_USAGE_MISTRAL_URL", closed),
        ("PERCH_STT_MODEL", &s(&fx.join("no-model"))),
    ]);
    let port = web.port().unwrap_or_else(|| panic!("perch web did not start: {}", web.log()));
    assert!(port != 4320 && port != 8787);
    std::fs::write(
        &info,
        format!("url=http://127.0.0.1:{port}/\nroot={}\nsocket={}\n", env.root.display(), env.socket),
    )
    .unwrap();
    let stop = env.root.join("stop");
    let end = Instant::now() + Duration::from_secs(1800);
    while !stop.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(250));
    }
    eprintln!("--- perch web log\n{}", web.log());
}

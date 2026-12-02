//! Port of TS `test/e2e-adopt.ts`: a plain pi with perch loaded (no role) announces itself;
//! writing an adopt request turns it into a worker in place, which writes its brief and reports.
mod common;

use common::TestEnv;
use common::fake_model::{ChatReq, FakeModel, Reply, directives, plan, text, tool};
use perch_core::store::{live_status, presences};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn brain(req: &ChatReq) -> Reply {
    plan(req, |batch| {
        if let Some(rest) = batch
            .split("Write a short brief of your current task to ")
            .nth(1)
        {
            let path = rest.split(" (goal").next().unwrap_or("").trim().to_string();
            return vec![
                tool(
                    "write",
                    json!({ "path": path, "content": "# tea\nWrite a haiku about tea.\nDone: the haiku file exists.\n" }),
                ),
                tool(
                    "report",
                    json!({ "headline": "haiku written", "milestones": ["write", "check"], "completed": 1 }),
                ),
                text("carrying on"),
            ];
        }
        if batch.contains("haiku about tea") {
            return vec![
                tool(
                    "bash",
                    json!({ "command": "echo 'steam over the cup' > tea.txt" }),
                ),
                text("written"),
            ];
        }
        directives(batch)
    })
}

#[test]
fn adopt_a_running_pi() {
    let env = TestEnv::new("e2e-adopt");
    let model = FakeModel::start(Arc::new(brain));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();

    // A plain pi session, as the user would start one, with perch loaded but no role.
    let ext = common::repo_root().join("pi-ext/perch.ts");
    let cmd = format!(
        "cd {} && pi --model fake/m --thinking off --session-dir '{}' -e '{}' 'You are writing a haiku about tea. Write it now, then stop.'",
        env.root.display(),
        env.root.join("sessions").display(),
        ext.display()
    );
    // The test tmux server may not run yet: start it with this session.
    assert!(
        env.tmux(&[
            "new-session",
            "-d",
            "-s",
            "plain",
            "-x",
            "200",
            "-y",
            "50",
            &cmd
        ])
        .status
        .success()
    );
    let me = env.until("presence", 60, || {
        presences(&paths)
            .into_iter()
            .find(|x| x.tmux.as_deref() == Some("plain"))
    });
    env.until("its own first task", 30, || {
        env.root.join("tea.txt").exists().then_some(())
    });
    std::thread::sleep(Duration::from_secs(1));

    std::fs::create_dir_all(paths.adopt(me.pid).parent().unwrap()).unwrap();
    std::fs::write(paths.adopt(me.pid), json!({ "name": "tea" }).to_string()).unwrap();
    let s = env.until("adopted worker reports", 60, || {
        live_status(&paths, "tea").filter(|s| s.headline != "starting" && !s.milestones.is_empty())
    });
    assert_eq!(s.pid, me.pid, "status pid is the adopted process");
    assert_eq!((s.headline.as_str(), s.completed), ("haiku written", 1));
    assert!(
        !presences(&paths).iter().any(|x| x.pid == me.pid),
        "no longer announced as adoptable"
    );
    env.until("brief written", 30, || {
        paths.brief("tea").exists().then_some(())
    });
    assert!(
        std::fs::read_to_string(paths.brief("tea"))
            .unwrap()
            .starts_with("# tea")
    );
}

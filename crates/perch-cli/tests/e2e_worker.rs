//! Port of TS `test/e2e-worker.ts`: the worker role end to end with a real `pi` on the fake model.
//! Started with `perch spawn` (the CLI); report -> asking -> the boss's answer -> done.
//! One test per binary: it sets the process environment.
mod common;

use common::fake_model::{FakeModel, directives, plan, tool};
use common::{TestEnv, inbox, msg};
use perch_core::store::{live_status, send_msg};
use perch_types::{MsgKind, State};
use serde_json::json;
use std::sync::Arc;

#[test]
fn worker_reports_asks_and_finishes() {
    let env = TestEnv::new("e2e-worker");
    let model = FakeModel::start(Arc::new(|req| {
        plan(req, |batch| {
            if batch.contains("Blue.") {
                vec![tool(
                    "report",
                    json!({ "headline": "picked blue", "completed": 3, "finished": true }),
                )]
            } else {
                directives(batch)
            }
        })
    }));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();

    let brief = env.root.join("brief.md");
    std::fs::write(
        &brief,
        "This is a test of the perch plumbing.\nTOOLS: [[\"report\", {\"headline\": \"test started\", \"milestones\": [\"one\", \"two\", \"three\"]}], [\"ask_boss\", {\"question\": \"Which color, red or blue?\"}]]\n",
    )
    .unwrap();
    let o = env.run(&["spawn", "t1", brief.to_str().unwrap()]);
    assert!(o.status.success(), "spawn: {}", common::err(&o));
    assert_eq!(
        common::out(&o),
        "Started t1 [none] in tmux session \"t1\" on fake/m. It will report its plan shortly.\n"
    );

    let s1 = env.until("status asking", 60, || {
        live_status(&paths, "t1").filter(|s| s.state == State::Asking)
    });
    assert_eq!(s1.headline, "test started");
    assert_eq!(s1.milestones, vec!["one", "two", "three"]);
    let q = env.until("question in the boss's inbox", 20, || {
        inbox(&paths, "boss")
            .into_iter()
            .find(|m| m["kind"] == "question")
    });
    assert_eq!(q["from"], "t1");
    assert!(q["text"].as_str().unwrap().contains("red or blue"), "{q}");
    let qref = q["ref"].as_str().expect("question ref").to_string();
    assert_eq!(s1.pending, vec![qref.clone()]);

    let mut answer = msg("boss", MsgKind::Answer, "Blue.");
    answer.ref_id = Some(qref);
    send_msg(&paths, "t1", answer).unwrap();
    let s2 = env.until("status done", 60, || {
        live_status(&paths, "t1").filter(|s| s.state == State::Done)
    });
    assert_eq!(
        (s2.headline.as_str(), s2.completed, s2.pending.len()),
        ("picked blue", 3, 0)
    );
    env.until("done message for the boss", 20, || {
        inbox(&paths, "boss")
            .into_iter()
            .find(|m| m["kind"] == "done")
    });
    let events: Vec<String> = common::read_jsonl(&paths.events("t1"))
        .iter()
        .filter_map(|e| e["state"].as_str().map(str::to_string))
        .collect();
    assert!(
        events.contains(&"asking".to_string()) && events.last().map(String::as_str) == Some("done"),
        "timeline {events:?}"
    );
    // The act line spawn writes for the chat.
    let chat = common::read_jsonl(&paths.chat());
    assert!(
        chat.iter()
            .any(|l| l["from"] == "act" && l["text"] == "started t1 (m, none)"),
        "{chat:?}"
    );
    // The model really got perch's worker tools.
    let tools = model.requests()[0].tool_names();
    assert!(
        tools.contains(&"report".to_string()) && tools.contains(&"ask_boss".to_string()),
        "{tools:?}"
    );
}

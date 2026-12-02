//! Port of TS `test/e2e-boss.ts`: boss + worker end to end with real `pi` on the fake model.
//! The boss is started with `perch boss`, the user talks with `perch say`. The boss spawns t2,
//! answers its question, explains a tap, asks the user and takes the user's answer.
mod common;

use common::fake_model::{ChatReq, FakeModel, Reply, directives, plan, text, tool};
use common::{TestEnv, msg, read_jsonl};
use perch_core::store::{append_chat, live_status, open_questions, send_msg};
use perch_types::{ChatLine, MsgKind, State};
use serde_json::{Value, json};
use std::sync::Arc;

const T2_BRIEF: &str = "Perch plumbing test.\nTOOLS: [[\"report\", {\"headline\": \"test started\", \"milestones\": [\"ask\", \"finish\"]}], [\"ask_boss\", {\"question\": \"Which color, red or blue?\"}]]";

fn boss_turns(batch: &str) -> Vec<Reply> {
    if batch.contains("Start a worker named t2") {
        return vec![
            tool("spawn", json!({ "name": "t2", "brief": T2_BRIEF })),
            text("Started t2."),
        ];
    }
    if let Some(rest) = batch.split("[t2 asks ").nth(1) {
        let qid: String = rest.chars().take_while(|c| *c != ']').collect();
        return vec![tool(
            "answer",
            json!({ "name": "t2", "question_id": qid, "answer": "blue" }),
        )];
    }
    if batch.contains(" tapped t2]") {
        return vec![text(
            "t2 is done: it picked blue, 2/2 milestones, nothing blocking.",
        )];
    }
    if batch.contains("Use ask_user") {
        return vec![
            tool(
                "ask_user",
                json!({ "question": "Tea or coffee?", "options": ["tea", "coffee"] }),
            ),
            text("Asked."),
        ];
    }
    if batch.contains(" answers ") && batch.contains("coffee") {
        return vec![text("Coffee it is.")];
    }
    Vec::new()
}

fn brain(req: &ChatReq) -> Reply {
    if req.tool_names().iter().any(|t| t == "spawn") {
        plan(req, boss_turns)
    } else {
        plan(req, |batch| {
            if batch.contains("blue") && !batch.contains("Read your brief") {
                vec![tool(
                    "report",
                    json!({ "headline": "picked blue", "completed": 2, "finished": true }),
                )]
            } else {
                directives(batch)
            }
        })
    }
}

#[test]
fn boss_spawns_answers_and_asks_the_user() {
    let env = TestEnv::new("e2e-boss");
    let model = FakeModel::start(Arc::new(brain));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let chat = || read_jsonl(&paths.chat());

    let o = env.run(&["boss"]);
    assert!(o.status.success(), "{}", common::err(&o));
    assert!(common::out(&o).starts_with(&format!(
        "boss started (fake/m), home {}: tmux attach -t boss",
        env.home.display()
    )));
    env.until("boss up", 30, || {
        live_status(&paths, "boss").filter(|s| s.pid > 0 && s.session_file.is_some())
    });
    let models: Value = env.until("models.json", 30, || {
        perch_core::fs_util::read_json::<Value>(&paths.models())
    });
    assert!(
        models["models"]
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x["id"] == "fake/m")),
        "{models}"
    );
    // Running already: perch boss only says so.
    let o = env.run(&["boss"]);
    assert!(common::out(&o).starts_with("boss is running (pid "));

    let o = env.run(&["say", "Start a worker named t2 with the brief I gave. When it asks about the color, answer blue yourself."]);
    assert!(o.status.success());
    env.until("act: started t2", 30, || {
        chat()
            .into_iter()
            .find(|l| l["from"] == "act" && l["text"].as_str().unwrap_or("").contains("started t2"))
    });
    env.until("boss reply in chat", 30, || {
        chat()
            .into_iter()
            .find(|l| l["from"] == "boss" && l["text"] == "Started t2.")
    });
    env.until("boss answered t2", 30, || {
        chat().into_iter().find(|l| {
            l["from"] == "act" && l["text"].as_str().unwrap_or("").contains("answered t2")
        })
    });
    let s = env.until("t2 done", 30, || {
        live_status(&paths, "t2").filter(|s| s.state == State::Done)
    });
    assert_eq!(s.headline, "picked blue");

    let before = chat().len();
    let mut tap = msg("user", MsgKind::Tap, "");
    tap.worker = Some("t2".into());
    send_msg(&paths, "boss", tap).unwrap();
    let line = env.until("tap explanation", 30, || {
        chat()
            .into_iter()
            .skip(before)
            .find(|l| l["from"] == "boss")
    });
    assert!(
        line["text"].as_str().unwrap().starts_with("t2 is done"),
        "{line}"
    );
    assert_eq!(
        line["worker"], "t2",
        "the explanation is linked to the tapped worker"
    );

    let o = env.run(&[
        "say",
        "Use ask_user to ask me whether I prefer tea or coffee.",
    ]);
    assert!(o.status.success());
    let q = env.until("question for the user", 30, || {
        open_questions(&paths).into_iter().next()
    });
    assert_eq!(
        (q.question.as_str(), q.options.clone()),
        (
            "Tea or coffee?",
            Some(vec!["tea".to_string(), "coffee".to_string()])
        )
    );
    let mut answered = serde_json::to_value(&q).unwrap();
    answered["answered"] = json!({ "ts": perch_core::fs_util::now_ms(), "text": "coffee" });
    std::fs::write(paths.question(&q.id), answered.to_string()).unwrap();
    append_chat(
        &paths,
        ChatLine {
            from: "user".into(),
            text: "coffee".into(),
            ref_id: Some(q.id.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut ua = msg("user", MsgKind::UserAnswer, "coffee");
    ua.ref_id = Some(q.id.clone());
    send_msg(&paths, "boss", ua).unwrap();
    env.until("boss took the answer", 30, || {
        let idle = live_status(&paths, "boss").is_some_and(|s| s.state == State::Idle);
        let took = read_jsonl(&paths.inbox_log("boss"))
            .iter()
            .any(|m| m["kind"] == "user_answer");
        (idle && took).then_some(())
    });
    env.until("the answer in the boss's conversation", 20, || {
        let sf = live_status(&paths, "boss").and_then(|s| s.session_file);
        let texts = common::session_user_texts(sf.as_deref());
        texts
            .iter()
            .any(|t| t.ends_with(&format!(" answers {} about general] coffee", q.id)))
            .then_some(())
    });
    // The widget above the boss's editor lists the worker.
    let pane = env.pane("boss");
    assert!(pane.contains("t2"), "boss terminal:\n{pane}");
}

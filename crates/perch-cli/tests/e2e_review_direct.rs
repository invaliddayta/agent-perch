//! End-to-end test of direct review feedback routing with real `pi` (on the fake model), tmux,
//! and `perch web`:
//! 1. Direct delivery to a running worker (verbatim comment + inline PNG) -> worker finishes ->
//!    `perch-web` auto-releases the snapshot and staged `media/review-*` hardlink.
//! 2. Ended worker (`state: stopped`, pi gone) -> `POST /api/reviews/comment` automatically resumes
//!    the worker, delivers the verbatim comment + image directly, sends boss only a one-line
//!    `MsgKind::Notice` FYI (`(resumed)`), and auto-releases once the worker reports finished.
//! 3. Unknown source worker -> falls back to the boss as `MsgKind::User`.
mod common;

use common::fake_model::{ChatReq, FakeModel, Reply, text, tool};
use common::{TestEnv, http_raw, inbox, msg};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::reviews::add_review;
use perch_core::store::{live_status, send_msg};
use perch_types::{ModelChoice, MsgKind, Role, State};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};

fn make_png(path: &Path) {
    // Valid 1x1 PNG so pi / multimodal image readers accept it cleanly.
    let png: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    std::fs::write(path, png).unwrap();
}

fn post_comment(port: u16, id: &str, index: usize, text: &str) -> u16 {
    let origin = format!("http://127.0.0.1:{port}");
    let body = json!({ "id": id, "index": index, "text": text }).to_string();
    http_raw(
        port,
        "POST",
        "/api/reviews/comment",
        &[("origin", &origin), ("content-type", "application/json")],
        body.as_bytes(),
    )
    .expect("POST /api/reviews/comment")
    .0
}

#[test]
fn direct_review_delivery_auto_resume_fallback_and_auto_release() {
    let env = TestEnv::new("e2e-review-direct");
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let seen_cb = seen.clone();
    let model = FakeModel::start(Arc::new(move |req: &ChatReq| -> Reply {
        let Some(u) = req.last_user() else {
            return text("ok");
        };
        let has_image = req
            .messages()
            .last()
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("image_url")));
        seen_cb.lock().unwrap().push((u.clone(), has_image));

        if u.contains("Direct media review feedback") {
            return tool(
                "report",
                json!({
                    "headline": "Applied review feedback",
                    "milestones": ["Apply feedback"],
                    "completed": 1,
                    "finished": true
                }),
            );
        }
        if u.contains("Start up") {
            return tool(
                "report",
                json!({
                    "headline": "Initial render ready",
                    "milestones": ["Render", "Polish"],
                    "completed": 1
                }),
            );
        }
        text("done")
    }));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({ "userName": "Alice" }));
    env.apply_to_process();

    let paths = env.paths();
    let web = env.web();
    let port = web.port().expect("perch web up");
    let png = env.root.join("render.png");
    make_png(&png);

    // 1) Launch a real worker and wait until it is idle.
    let opts = LaunchOptions {
        name: "rev-w".into(),
        role: Role::Worker,
        choice: ModelChoice { model: "fake/m".into(), thinking: "off".into() },
        start_dir: env.root.to_string_lossy().into_owned(),
        prompt: Some("Start up and report.".into()),
        session_file: None,
        identity: None,
        routine: false,
    };
    assert!(launch(&paths, &opts).ok);
    let initial = env.until("rev-w idle", 60, || {
        live_status(&paths, "rev-w").filter(|s| s.state == State::Idle && s.completed == 1)
    });

    // 2) Direct review feedback to running worker -> worker gets verbatim text + image ->
    //    worker calls report(finished: true) -> perch-web auto-releases snapshot + media link.
    let item1 = add_review(&paths, "Lighting v1", "How is the key light?", "rev-w", &[&png]).unwrap();
    let comment1 = "Warm up the key light by 15% and keep rim crisp.";
    assert_eq!(post_comment(port, &item1.id, 0, comment1), 200);

    // Boss gets only a one-line Notice FYI (never MsgKind::User).
    let boss_msgs = inbox(&paths, "boss");
    let fyi1 = boss_msgs
        .iter()
        .find(|m| m["id"] == format!("review-fyi-{}-0", item1.id))
        .expect("boss FYI for live delivery");
    assert_eq!((fyi1["from"].as_str(), fyi1["kind"].as_str()), (Some("perch"), Some("notice")));
    assert!(fyi1["text"].as_str().unwrap().contains("review feedback from Alice for rev-w delivered directly:"));

    // Wait for worker to receive feedback + image and report finished.
    env.until("rev-w received feedback and finished", 60, || {
        let got_feedback = seen
            .lock()
            .unwrap()
            .iter()
            .any(|(t, img)| t.contains(comment1) && *img);
        let done = live_status(&paths, "rev-w").is_some_and(|s| s.state == State::Done);
        (got_feedback && done).then_some(())
    });

    // Wait for perch-web's background sweep (every 5s) to auto-release snapshot & staged media file.
    let snap1 = paths.review_feedback().join(format!("{}-0", item1.id));
    let link1 = paths.media(&format!("review-{}-0.png", item1.id));
    env.until("snapshot 1 auto-released", 20, || (!snap1.exists() && !link1.exists()).then_some(()));

    // 3) End the worker cleanly so its pi is stopped/gone.
    perch_core::dead::record_end_intent(&paths, "rev-w", perch_core::fs_util::now_ms());
    send_msg(&paths, "rev-w", msg("boss", MsgKind::End, "")).unwrap();
    env.until("rev-w pi exited", 30, || (!common::pid_alive(initial.pid)).then_some(()));
    env.until("rev-w stopped", 15, || {
        live_status(&paths, "rev-w").filter(|s| s.state == State::Stopped)
    });

    // 4) Send review feedback for the ENDED worker -> auto-resumed -> verbatim comment + image
    //    delivered -> boss gets "(resumed)" FYI -> worker finishes -> snapshot auto-released!
    let item2 = add_review(&paths, "Lighting v2", "Check v2", "rev-w", &[&png]).unwrap();
    let comment2 = "Perfect tone, just boost contrast slightly on the floor.";
    assert_eq!(post_comment(port, &item2.id, 0, comment2), 200);

    let boss_msgs2 = inbox(&paths, "boss");
    let fyi2 = boss_msgs2
        .iter()
        .find(|m| m["id"] == format!("review-fyi-{}-0", item2.id))
        .expect("boss FYI for resumed delivery");
    assert_eq!((fyi2["from"].as_str(), fyi2["kind"].as_str()), (Some("perch"), Some("notice")));
    assert!(fyi2["text"].as_str().unwrap().contains("(resumed)"));

    env.until("resumed rev-w received feedback and finished", 60, || {
        let got_feedback = seen
            .lock()
            .unwrap()
            .iter()
            .any(|(t, img)| t.contains(comment2) && *img);
        let done = live_status(&paths, "rev-w")
            .is_some_and(|s| s.state == State::Done && s.pid != initial.pid);
        (got_feedback && done).then_some(())
    });

    let snap2 = paths.review_feedback().join(format!("{}-0", item2.id));
    let link2 = paths.media(&format!("review-{}-0.png", item2.id));
    env.until("snapshot 2 auto-released", 20, || (!snap2.exists() && !link2.exists()).then_some(()));

    // 5) Unknown source -> falls back to boss inbox as MsgKind::User.
    let item3 = add_review(&paths, "Mystery", "Check", "ghost-worker", &[&png]).unwrap();
    assert_eq!(post_comment(port, &item3.id, 0, "Who owns this?"), 200);
    let boss_msgs3 = inbox(&paths, "boss");
    let fb = boss_msgs3
        .iter()
        .find(|m| m["id"] == format!("review-{}-0", item3.id))
        .expect("unknown source falls back to boss");
    assert_eq!((fb["from"].as_str(), fb["kind"].as_str()), (Some("user"), Some("user")));
    assert!(fb["text"].as_str().unwrap().contains("Please route this media review feedback"));
    assert!(fb["text"].as_str().unwrap().contains("Who owns this?"));
}

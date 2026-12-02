//! Port of TS `test/e2e-images.ts` on the fake model (TS used a real model and asked it for the
//! colour; here the model requests themselves are inspected): the user sends an image through the
//! dashboard API, the boss's model request carries it, the boss forwards it to a worker with
//! `tell` and the worker's model request carries it too. A file uploaded with /api/upload is
//! forwarded with `tell`'s files and read by the worker. Then the boss asks the user something,
//! the user answers in the chat and the boss closes the question (how = chat).
//! One test per binary: it sets the process environment.
mod common;

use common::fake_model::{ChatReq, FakeModel, Reply, plan, text, text_of, tool};
use common::{Checks, TestEnv, b64, http, http_raw, png, read_jsonl};
use perch_core::store::{live_status, open_questions};
use perch_types::State;
use serde_json::{Value, json};
use std::sync::Arc;

const COLOR_Q: &str = "What color is this picture? One word.";
const EYE_BRIEF: &str =
    "Wait for a message from the boss and do what it says. Use only the read and report tools.";

/// The first `[<tag>: <path> ...]` line anywhere in the request's user messages.
fn attached(req: &ChatReq, tag: &str) -> Option<String> {
    let pat = format!("[{tag}: ");
    req.messages()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| text_of(&m["content"]))
        .find_map(|t| {
            let i = t.find(&pat)?;
            let rest = &t[i + pat.len()..];
            Some(rest.split([' ', ']']).next()?.to_string())
        })
}

fn brain(data_url: String, home: std::path::PathBuf) -> impl Fn(&ChatReq) -> Reply {
    move |req: &ChatReq| {
        let sees = req.image_urls().contains(&data_url);
        if req.tool_names().iter().any(|t| t == "spawn") {
            // The boss. A worker is known to `tell` once its pi wrote its first status (as in TS:
            // a real model's next call comes later); wait for that before the tell.
            if req.messages().last().is_some_and(|m| {
                m["role"] == "tool" && text_of(&m["content"]).starts_with("Started eye")
            }) {
                let st = perch_core::Paths::new(&home).status("eye");
                for _ in 0..200 {
                    if st.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            plan(req, |batch| {
                if batch.contains(COLOR_Q) {
                    vec![text(if sees { "Green." } else { "I see no image." })]
                } else if batch.contains("Start a worker named eye") {
                    let img = attached(req, "image attached").unwrap_or_default();
                    vec![
                        tool("spawn", json!({ "name": "eye", "brief": EYE_BRIEF })),
                        tool("tell", json!({ "name": "eye", "message": "Report the main color of this image as your headline, with finished true.", "images": [img] })),
                        text("Started eye and sent it the image."),
                    ]
                } else if batch.contains("send eye the attached file") {
                    let f = attached(req, "file attached").unwrap_or_default();
                    vec![
                        tool("tell", json!({ "name": "eye", "message": "Read the attached file and report its secret word as your headline, with finished true.", "files": [f] })),
                        text("Sent."),
                    ]
                } else if batch.contains("use ask_user") {
                    vec![tool(
                        "ask_user",
                        json!({ "question": "Tabs or spaces?", "options": ["tabs", "spaces"] }),
                    )]
                } else if batch.contains("Spaces.") {
                    let q = open_questions(&perch_core::Paths::new(&home))
                        .into_iter()
                        .next()
                        .map(|q| q.id)
                        .unwrap_or_default();
                    vec![
                        tool(
                            "close_question",
                            json!({ "question_id": q, "summary": "spaces" }),
                        ),
                        text("Spaces it is."),
                    ]
                } else {
                    Vec::new()
                }
            })
        } else {
            // The worker: a tool result with the secret word -> report it.
            if let Some(m) = req.messages().last()
                && m["role"] == "tool"
                && let Some(i) = text_of(&m["content"]).find("The secret word is ")
            {
                let t = text_of(&m["content"]);
                let word: String = t[i + 19..]
                    .chars()
                    .take_while(|c| c.is_alphanumeric())
                    .collect();
                return tool("report", json!({ "headline": word, "finished": true }));
            }
            plan(req, |batch| {
                if batch.contains("Report the main color") {
                    let h = if sees { "green" } else { "no image" };
                    vec![tool("report", json!({ "headline": h, "finished": true }))]
                } else if batch.contains("Read the attached file") {
                    let f = attached(req, "file attached").unwrap_or_default();
                    vec![tool("read", json!({ "path": f }))]
                } else {
                    Vec::new()
                }
            })
        }
    }
}

#[test]
fn images_files_and_a_chat_answered_question() {
    let env = TestEnv::new("e2e-images");
    let img = png(96, 96, [0, 170, 0]);
    let data = b64(&img);
    let model = FakeModel::start(Arc::new(brain(
        format!("data:image/png;base64,{data}"),
        env.home.clone(),
    )));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let chat = || read_jsonl(&paths.chat());
    let mut c = Checks::default();

    let web = env.web();
    let port = web.port().unwrap_or_else(|| panic!("perch web: {}", web.log()));
    let o = env.run(&["boss"]);
    assert!(o.status.success(), "{}", common::err(&o));
    env.until("boss up", 30, || {
        live_status(&paths, "boss").filter(|s| s.pid > 0 && s.session_file.is_some())
    });
    let post = |body: Value| http(port, "POST", "/api/chat", Some(&body)).map(|(_, v)| v);

    // 1. The user sends an image; it is stored, served, and reaches the boss's model request.
    let n = chat().len();
    let sent = post(json!({ "text": COLOR_Q, "images": [{ "mimeType": "image/png", "data": data }] }));
    assert_eq!(sent, Some(json!({ "ok": true })), "POST /api/chat");
    let line = chat()
        .into_iter()
        .skip(n)
        .find(|l| l["from"] == "user")
        .expect("user chat line");
    let name = line["images"][0].as_str().expect("chat line has an image").to_string();
    let (code, head, body) = http_raw(port, "GET", &format!("/media/{name}"), &[], b"").unwrap();
    c.ok(
        code == 200 && head.contains("content-type: image/png") && body == img,
        format!("image stored and served: /media/{name} ({code})"),
    );
    let reply = env.until("boss reply", 30, || {
        chat().into_iter().skip(n).find(|l| l["from"] == "boss")
    });
    c.ok(reply["text"] == "Green.", format!("boss: {}", reply["text"]));
    let data_url = format!("data:image/png;base64,{data}");
    c.ok(
        model.requests().iter().any(|r| {
            r.tool_names().iter().any(|t| t == "spawn") && r.image_urls().contains(&data_url)
        }),
        "the boss's model request carries the image bytes",
    );

    // 2. The boss forwards it to a worker with tell; the worker's request carries it.
    let n = chat().len();
    post(json!({ "text": format!("Start a worker named eye with this brief, word for word: \"{EYE_BRIEF}\" Then use tell to send eye the image I sent before.") }));
    let told = env.until("told eye with the image", 60, || {
        chat().into_iter().skip(n).find(|l| {
            l["from"] == "act"
                && l["text"].as_str().unwrap_or("").starts_with("told eye")
                && l["images"].as_array().is_some_and(|a| !a.is_empty())
        })
    });
    c.ok(
        told["text"].as_str().unwrap_or("").ends_with("(+1 image)"),
        format!("act line: {}", told["text"]),
    );
    let eye = env.until("eye done", 60, || {
        live_status(&paths, "eye").filter(|s| s.state == State::Done)
    });
    c.ok(eye.headline == "green", format!("eye: \"{}\"", eye.headline));
    c.ok(
        model.requests().iter().any(|r| {
            !r.tool_names().iter().any(|t| t == "spawn") && r.image_urls().contains(&data_url)
        }),
        "the worker's model request carries the same image bytes",
    );

    // 2b. A file (not an image): uploaded, forwarded with tell's files, read by the worker.
    let word = format!("kumquat{}", std::process::id() % 1000);
    let (code, _, up) = http_raw(
        port,
        "POST",
        "/api/upload?name=secret%20note.md",
        &[],
        format!("# Note\n\nThe secret word is {word}.\n").as_bytes(),
    )
    .unwrap();
    let up: Value = serde_json::from_slice(&up).unwrap_or(Value::Null);
    let fname = up["name"].as_str().unwrap_or_else(|| panic!("upload {code}: {up}")).to_string();
    let n = chat().len();
    post(json!({ "text": "Use tell to send eye the attached file, with the message: \"Read the attached file and report its secret word.\"", "files": [fname] }));
    env.until("told eye with the file", 60, || {
        chat().into_iter().skip(n).find(|l| {
            l["from"] == "act"
                && l["text"].as_str().unwrap_or("").starts_with("told eye")
                && l["files"].as_array().is_some_and(|a| !a.is_empty())
        })
    });
    let eye2 = env.until("eye read the file", 60, || {
        live_status(&paths, "eye").filter(|s| s.headline.contains(&word))
    });
    c.ok(true, format!("file forwarded and read: \"{}\"", eye2.headline));

    // 3. A question answered in the chat gets closed.
    post(json!({ "text": "Test: use ask_user to ask me 'Tabs or spaces?' with the options tabs and spaces. Then end your turn without saying more." }));
    let q = env.until("open question", 30, || open_questions(&paths).into_iter().next());
    c.ok(q.question == "Tabs or spaces?", format!("asked: {}", q.question));
    env.until("boss idle", 30, || {
        live_status(&paths, "boss").filter(|s| s.state == State::Idle)
    });
    post(json!({ "text": "Spaces." }));
    env.until("question closed", 30, || {
        open_questions(&paths).is_empty().then_some(())
    });
    let closed: perch_types::Question =
        perch_core::fs_util::read_json(&paths.question(&q.id)).unwrap();
    let a = closed.answered.expect("answered");
    c.ok(
        a.how.as_deref() == Some("chat") && a.text == "spaces",
        format!("closed: {:?} · {}", a.how, a.text),
    );
    let st = common::http_get(port, "/api/state").unwrap_or(Value::Null);
    c.ok(
        st["questions"].as_array().is_some_and(|q| q.is_empty()),
        "dashboard has no open questions",
    );
    c.finish();
}

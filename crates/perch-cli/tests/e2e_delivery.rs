//! Port of TS `test/e2e-delivery.ts`: delivery receipts with a real `pi` on the fake model.
//! Messages to a busy worker land after its running command, together; the boss and the dashboard
//! (`perch web` on a free loopback port) see what has not landed; nothing is lost or doubled when
//! pi dies between taking a message and landing it, when the boss stops the run, or on Escape;
//! the boss gets one late notice; `perch notify` starts a run on an idle worker.
mod common;

use common::fake_model::{FakeModel, default_brain};
use common::{TestEnv, http_get, msg, read_jsonl, session_user_texts};
use perch_bridge::boss::{late_mail, mail_detail, worker_table};
use perch_core::fs_util::now_ms;
use perch_core::launch::{LaunchOptions, launch, resume};
use perch_core::store::{hold_picked, live_status, mailbox, read_status, send_msg};
use perch_types::{Mail, ModelChoice, Msg, MsgKind, Picked, Role, State, Status};
use serde_json::{Value, json};
use std::time::Duration;

struct Ctx<'a> {
    env: &'a TestEnv,
    paths: perch_core::Paths,
}

impl Ctx<'_> {
    fn tell(&self, text: &str) -> Msg {
        send_msg(&self.paths, "w", msg("boss", MsgKind::Message, text)).unwrap()
    }
    fn receipts(&self) -> Vec<Value> {
        read_jsonl(&self.paths.inbox_log("w"))
            .into_iter()
            .filter(|l| l.get("kind").is_none())
            .collect()
    }
    fn landed_at(&self, id: &str) -> Option<u64> {
        self.receipts()
            .iter()
            .find(|r| r["id"] == id && r["state"] == "landed")
            .and_then(|r| r["at"].as_u64())
    }
    fn in_session(&self, text: &str) -> usize {
        let sf = read_status(&self.paths, "w").and_then(|s| s.session_file);
        session_user_texts(sf.as_deref())
            .iter()
            .filter(|t| t.contains(text))
            .count()
    }
    fn busy_in(&self, cmd: &str) -> Status {
        self.env.until(&format!("worker busy in {cmd}"), 60, || {
            live_status(&self.paths, "w").filter(|s| {
                s.tool.as_ref().is_some_and(|t| {
                    t.name == "bash" && t.detail.as_deref().unwrap_or("").contains(cmd)
                })
            })
        })
    }
    fn mail_is(&self, what: &str, n: usize, state: Option<&str>) -> Vec<Mail> {
        self.env.until(what, 30, || {
            let m = mailbox(&self.paths, "w");
            (m.len() == n && state.is_none_or(|st| m.iter().all(|x| x.state == st))).then_some(m)
        })
    }
    fn idle(&self, what: &str) {
        self.env.until(what, 30, || {
            live_status(&self.paths, "w")
                .filter(|s| s.state == State::Idle && s.tool.is_none())
                .map(|_| ())
        });
    }
}

#[test]
fn delivery_receipts() {
    let mut env = TestEnv::new("e2e-delivery");
    env.set("PERCH_LATE_MIN", "0.05"); // 3 seconds, for the boss's late notice
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    let c = Ctx {
        env: &env,
        paths: paths.clone(),
    };
    let choice = ModelChoice {
        model: "fake/m".into(),
        thinking: String::new(),
    };
    let work = env.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    // A boss status, so late_mail and the worker table have a boss to belong to (no boss pi runs).
    let now = now_ms();
    let boss = json!({ "name": "boss", "role": "boss", "state": "idle", "headline": "", "milestones": [], "completed": 0, "started": now,
        "updated": now, "heartbeat": now, "pid": std::process::id(), "cost": 0, "tokens": 0, "activity": [], "activityAt": now, "pending": [] });
    std::fs::create_dir_all(paths.agent("boss")).unwrap();
    std::fs::write(paths.status("boss"), boss.to_string()).unwrap();
    let opts = |name: &str, role: Role, prompt: Option<&str>| LaunchOptions {
        name: name.into(),
        role,
        choice: choice.clone(),
        start_dir: work.to_string_lossy().into_owned(),
        prompt: prompt.map(str::to_string),
        session_file: None,
        identity: None,
        routine: false,
    };

    // The dashboard for the receipt display.
    let (_web, port) = env.web_or_skip("/api/state check");

    let mut ck = common::Checks::default();
    // 1. A busy worker: two messages wait behind its running command, then land together.
    let r = launch(&paths, &opts("w", Role::Worker, Some("RUN: sleep 9")));
    assert!(r.ok, "launch: {:?}", r.error);
    let busy = c.busy_in("sleep 9");
    let m1 = c.tell("first while busy");
    let m2 = c.tell("second while busy");
    c.mail_is("both messages picked into pi's queue", 2, Some("picked"));
    let table = worker_table(&paths, false, now_ms());
    // TS: /2 messages not landed \(oldest: tell \d+s ago, in its pi's queue, lands after its current tool calls; it is in bash since \d+s \(sleep 9\)\)/
    let shown = table.split("2 messages not landed (oldest: tell ").nth(1).and_then(|r| {
        let r = r.trim_start_matches(|c: char| c.is_ascii_digit()).strip_prefix("s ago, in its pi's queue, lands after its current tool calls; it is in bash since ")?;
        r.trim_start_matches(|c: char| c.is_ascii_digit()).strip_prefix("s (sleep 9))")
    });
    ck.ok(shown.is_some(), format!("workers shows them: {table}"));
    let detail = mail_detail(&paths, &live_status(&paths, "w").unwrap(), now_ms());
    ck.ok(
        detail.contains(&m1.id) && detail.contains(&m2.id) && detail.contains("first while busy"),
        format!("peek: {detail}"),
    );
    if let Some(port) = port {
        let st = env.until("dashboard state", 20, || http_get(port, "/api/state"));
        let card = st["workers"]
            .as_array()
            .and_then(|ws| ws.iter().find(|w| w["name"] == "w"))
            .cloned()
            .unwrap_or_default();
        ck.ok(
            card["mail"]
                .as_array()
                .is_some_and(|m| m.len() == 2 && m.iter().all(|x| x["state"] == "picked"))
                && card["tool"]["name"] == "bash",
            format!("/api/state carries the waiting messages and the running tool: {card}"),
        );
    }
    std::thread::sleep(Duration::from_millis(3200));
    let late = late_mail(&paths, now_ms());
    ck.ok(
        late.contains(&m1.id) && late.contains(&m2.id) && late.contains("Not landed after"),
        format!("late notice: {late}"),
    );
    ck.ok(
        late_mail(&paths, now_ms()).is_empty(),
        format!(
            "{}: {:?}",
            "the notice comes once, not again",
            late_mail(&paths, now_ms())
        ),
    );
    env.until("both landed", 30, || {
        c.landed_at(&m1.id).zip(c.landed_at(&m2.id))
    });
    let tool_end = busy.tool.as_ref().unwrap().since + 9000;
    ck.ok(
        c.landed_at(&m1.id).unwrap() + 500 >= tool_end
            && c.landed_at(&m2.id).unwrap() + 500 >= tool_end,
        "they landed only after the command ended".to_string(),
    );
    // "landed" is written when pi takes the messages, just before it sends the model request.
    let together = env.until("request with the messages", 20, || {
        model
            .requests()
            .into_iter()
            .find(|r| r.new_users().iter().any(|u| u.contains("first while busy")))
    });
    ck.ok(
        together
            .new_users()
            .iter()
            .any(|u| u.contains("second while busy"))
            && together.last_role() == "user",
        "both reached the model in one request".to_string(),
    );
    ck.ok(
        (
            c.in_session("first while busy"),
            c.in_session("second while busy"),
        ) == (1, 1),
        format!(
            "{}: {:?}",
            "each is in the session once",
            (
                c.in_session("first while busy"),
                c.in_session("second while busy")
            )
        ),
    );
    ck.ok(
        mailbox(&paths, "w").is_empty()
            && !paths.picked("w").join(format!("{}.json", m1.id)).exists(),
        "nothing left waiting".to_string(),
    );
    late_mail(&paths, now_ms());
    let late_file: Option<Vec<String>> = perch_core::fs_util::read_json(&paths.late());
    ck.ok(
        late_file == Some(Vec::new()),
        format!("{}: {:?}", "late.json forgets landed messages", late_file),
    );
    c.idle("worker idle");

    // 2. pi dies between taking a message and landing it: resume delivers it exactly once.
    c.tell("RUN: sleep 60");
    let busy2 = c.busy_in("sleep 60");
    let m3 = c.tell("after crash");
    c.mail_is("message picked", 1, Some("picked"));
    // And a stale picked file for a message that did land already (its pi died before clearing it).
    let stale = Picked {
        msg: Msg {
            id: "mstale".into(),
            ..m1.clone()
        },
        picked_at: Some(m1.ts),
        pid: Some(1),
        expect: Some("[boss] first while busy".into()),
        tries: Some(1),
        held: None,
    };
    hold_picked(&paths, "w", &stale).unwrap();
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &busy2.pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    env.until("worker dead", 20, || {
        live_status(&paths, "w").filter(|s| s.state == State::Dead)
    });
    ck.ok(
        mailbox(&paths, "w").len() == 2,
        format!(
            "{}: {:?}",
            "after the crash both still count as not landed",
            mailbox(&paths, "w").len()
        ),
    );
    let r = resume(&paths, "w");
    assert!(r.ok, "resume: {:?}", r.error);
    env.until("the message landed after resume", 60, || {
        c.landed_at(&m3.id)
    });
    env.until("stale one settled", 20, || {
        c.receipts()
            .iter()
            .any(|x| x["id"] == "mstale")
            .then_some(())
    });
    ck.ok(
        c.in_session("after crash") == 1,
        format!(
            "{}: {:?}",
            "the message taken before the crash landed exactly once",
            c.in_session("after crash")
        ),
    );
    let why = c
        .receipts()
        .iter()
        .find(|x| x["id"] == "mstale")
        .map(|x| x["why"].clone());
    let got = (c.in_session("first while busy"), why);
    ck.ok(
        got == (1, Some(json!("found in the session"))),
        format!("a picked message already in the session is not delivered again (dedupe): {got:?}"),
    );
    ck.ok(
        c.receipts()
            .iter()
            .any(|x| x["id"] == m3.id.as_str() && x["state"] == "again"),
        "inbox.log notes the redelivery".to_string(),
    );
    env.until("worker idle after resume", 30, || {
        live_status(&paths, "w")
            .filter(|s| s.state == State::Idle && s.pid != busy2.pid)
            .map(|_| ())
    });

    // 3. The boss stops a long command so its message lands at once.
    c.tell("RUN: sleep 60");
    c.busy_in("sleep 60");
    let m4 = c.tell("after stop");
    c.mail_is("picked", 1, Some("picked"));
    let t4 = now_ms();
    send_msg(&paths, "w", msg("boss", MsgKind::Stop, "")).unwrap();
    let at4 = env.until("landed after stop", 20, || c.landed_at(&m4.id));
    ck.ok(
        at4 - t4 < 15_000 && c.in_session("after stop") == 1,
        format!("after the boss's stop it landed in {} ms, once", at4 - t4),
    );
    env.until("idle after stop", 30, || {
        live_status(&paths, "w")
            .filter(|s| s.state == State::Idle)
            .map(|_| ())
    });

    // 3b. Two waiting messages are replayed after stop. The first starts another tool; the answer
    // must steer that tool's run, not race to start a second prompt.
    c.tell("RUN: sleep 61");
    c.busy_in("sleep 61");
    let restart = c.tell("RUN: sleep 3");
    c.mail_is("restart instruction picked first", 1, Some("picked"));
    let mut a = msg("boss", MsgKind::Answer, "answer after stop");
    a.ref_id = Some("q-regression".into());
    let answer = send_msg(&paths, "w", a).unwrap();
    c.mail_is("both waiting before stop", 2, Some("picked"));
    let pane_log = env.root.join("pane.log");
    assert!(
        env.tmux(&[
            "pipe-pane",
            "-t",
            "=w:",
            &format!("cat > {}", pane_log.display())
        ])
        .status
        .success()
    );
    send_msg(&paths, "w", msg("boss", MsgKind::Stop, "")).unwrap();
    let restarted = c.busy_in("sleep 3");
    env.until("both messages landed", 20, || {
        c.landed_at(&restart.id).zip(c.landed_at(&answer.id))
    });
    ck.ok(
        c.landed_at(&answer.id).unwrap() >= restarted.tool.as_ref().unwrap().since + 2500
            && c.in_session("answer after stop") == 1,
        "answer after stop steered the new command and landed once".to_string(),
    );
    ck.ok(
        !std::fs::read_to_string(&pane_log)
            .unwrap_or_default()
            .contains("Agent is already processing a prompt"),
        "no prompt race".to_string(),
    );
    env.until("idle after stop race", 30, || {
        live_status(&paths, "w")
            .filter(|s| s.state == State::Idle)
            .map(|_| ())
    });

    // 4. Escape in the terminal: the queued message is held, and lands with the next run.
    c.tell("RUN: sleep 60");
    c.busy_in("sleep 60");
    let m5 = c.tell("after escape");
    c.mail_is("picked", 1, Some("picked"));
    env.tmux(&["send-keys", "-t", "=w:", "Escape"]);
    c.mail_is("held", 1, Some("held"));
    std::thread::sleep(Duration::from_secs(3));
    ck.ok(
        mailbox(&paths, "w")
            .first()
            .is_some_and(|m| m.state == "held")
            && c.in_session("after escape") == 0
            && live_status(&paths, "w").is_some_and(|s| s.state != State::Working),
        "held while the worker stays stopped".to_string(),
    );
    let pane = env.pane("w");
    ck.ok(
        !pane.contains("after escape") && pane.contains("1 message held for the next run"),
        format!("editor emptied, footer says held:\n{pane}"),
    );
    let m6 = c.tell("next run");
    env.until("both landed", 30, || {
        c.landed_at(&m5.id).zip(c.landed_at(&m6.id))
    });
    ck.ok(
        (c.in_session("after escape"), c.in_session("next run")) == (1, 1),
        format!(
            "{}: {:?}",
            "the held message landed with the next run, once",
            (c.in_session("after escape"), c.in_session("next run"))
        ),
    );

    // 5. The boss gets one [perch] notice for a message that waits too long, not in the user's chat.
    let r = launch(&paths, &opts("boss", Role::Boss, None));
    assert!(r.ok, "boss launch: {:?}", r.error);
    let me = std::process::id();
    env.until("boss up", 30, || {
        live_status(&paths, "boss").filter(|s| s.pid != me && s.session_file.is_some())
    });
    c.idle("worker idle");
    c.tell("RUN: sleep 20");
    c.busy_in("sleep 20");
    let m7 = c.tell("late one");
    let boss_saw = || {
        let sf = read_status(&paths, "boss").and_then(|s| s.session_file);
        session_user_texts(sf.as_deref())
            .into_iter()
            .filter(|t| t.contains(&m7.id))
            .collect::<Vec<_>>()
    };
    env.until("boss notified", 30, || {
        (!boss_saw().is_empty()).then_some(())
    });
    std::thread::sleep(Duration::from_secs(4));
    let seen = boss_saw();
    ck.ok(
        seen.len() == 1 && seen[0].starts_with("[perch] Not landed after"),
        format!("one [perch] notice: {seen:?}"),
    );
    ck.ok(
        !read_jsonl(&paths.chat())
            .iter()
            .any(|l| l["text"].as_str().unwrap_or("").contains("[perch]")),
        "notice not in the chat".to_string(),
    );
    env.until("late one landed", 30, || c.landed_at(&m7.id));

    // 6. `perch notify`: an idle worker gets "[perch] <text>" as a new run.
    c.idle("worker idle for notify");
    ck.ok(
        read_status(&paths, "w")
            .and_then(|s| s.caps)
            .is_some_and(|c| c.iter().any(|x| x == "notify")),
        "status.json caps has notify".to_string(),
    );
    let o = env
        .perch(&["notify", "w", "job demo finished: exit 0 after 3 s"])
        .env("PERCH_NAME", "w")
        .output()
        .unwrap();
    ck.ok(
        o.status.success() && common::out(&o).trim().starts_with('m'),
        "perch notify prints the message id".to_string(),
    );
    env.until("notify landed", 30, || {
        (c.in_session("[perch] job demo finished: exit 0 after 3 s") == 1).then_some(())
    });
    ck.ok(
        model.requests().iter().any(|r| {
            r.new_users()
                .iter()
                .any(|u| u == "[perch] job demo finished: exit 0 after 3 s")
        }),
        "the idle worker started a run with it".to_string(),
    );
    let o = env.run(&["notify", "nobody", "x"]);
    ck.ok(
        o.status.code() == Some(1) && common::err(&o).contains("no agent named nobody"),
        "an unknown agent is an error",
    );
    ck.finish();
}

//! Rust stdio NDJSON engine for Pi extension integration (`perch ext-bridge`).
//! Owns 100% of boss (11 tools, prompt, widget, chat bridge, late mail),
//! worker (2 tools, prompt, settled/noProgress, recovery note),
//! dormant (`present/` + `adopt/`), and runtime (notify watcher, heartbeat, delivery receipts).

pub mod boss;
pub mod dormant;
pub mod engine;
pub mod protocol;
pub mod runtime;
pub mod stdio;
pub mod worker;

pub use engine::BridgeEngine;
pub use protocol::{BridgeCommand, HostMessage, ToolDef};
pub use stdio::run_stdio;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boss::{boss_prompt, boss_tool_defs, boss_workers_section, late_mail, worker_table};
    use crate::protocol::*;
    use crate::worker::{worker_prompt, worker_tool_defs};
    use perch_core::fs_util::{now_ms, read_json, read_jsonl, write_json, write_text};
    use perch_core::paths::Paths;
    use perch_core::store::{mailbox, read_picked, read_status, recent_mail, send_msg};
    use perch_types::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn sample_worker_status(name: &str, state: State, pid: u32, now: u64) -> Status {
        Status {
            name: name.into(),
            role: Role::Worker,
            state,
            headline: "building crate".into(),
            milestones: vec!["design".into(), "implement".into(), "test".into()],
            completed: 1,
            started: now,
            updated: now,
            heartbeat: now,
            pid,
            tmux: Some(name.into()),
            model: Some("anthropic/claude-opus-5-5".into()),
            thinking: Some("high".into()),
            cost: 1.25,
            tokens: 50_000,
            context: Some(22),
            ctx_tokens: Some(40_000),
            ctx_window: Some(200_000),
            ctx_limit: Some(183_616),
            compacted: None,
            activity: vec![0; 12],
            activity_at: now,
            pending: vec![],
            session_file: None,
            error: None,
            signal: None,
            tool: None,
            caps: Some(vec!["notify".into()]),
            where_dir: Some("~/proj".into()),
            node: None,
            identity: None,
            offline: None,
            routine: None,
            archived: None,
            mail: None,
            background: None,
            subagent_cost: None,
        }
    }

    #[test]
    fn boss_registers_11_tools_sets_long_cache_and_executes_tools() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let mut engine = BridgeEngine::new(paths.clone());
        let t0 = now_ms();
        let cmds = engine.handle_host(
            HostMessage::Init {
                pid: std::process::id(),
                ppid: 1,
                uptime_ms: 100,
                env_role: Some("boss".into()),
                env_name: None,
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("boss".into()),
                columns: Some(120),
            },
            t0,
        );
        assert_eq!(cmds.len(), 1);
        match &cmds[0] {
            BridgeCommand::Ready {
                mode,
                cache_retention,
                tools,
                done_flag,
                ..
            } => {
                assert_eq!(mode, "boss");
                assert_eq!(cache_retention.as_deref(), Some("long"));
                assert_eq!(tools.len(), 12);
                assert!(!done_flag);
            }
            other => panic!("expected Ready, got {other:?}"),
        }
        assert_eq!(boss_tool_defs(&paths).len(), 12);

        // Start boss session
        let scmds = engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into_owned(),
                session_file: None,
                session_name: Some("boss".into()),
                model: Some("anthropic/claude-opus-5-5".into()),
                thinking: Some("high".into()),
                has_ui: true,
                mode: Some("tui".into()),
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: Some(120),
            },
            t0 + 10,
        );
        assert!(scmds.iter().any(|c| matches!(c, BridgeCommand::SetWidget { key, .. } if key == "perch")));

        // Seed a live worker
        let w1 = sample_worker_status("alpha", State::Working, std::process::id(), t0);
        write_json(&paths.status("alpha"), &w1).unwrap();
        write_text(&paths.brief("alpha"), "# Alpha\nBuild it.\n").unwrap();

        // Execute `workers`
        let res = engine.handle_host(
            HostMessage::ToolCall {
                id: "c1".into(),
                name: "workers".into(),
                params: json!({}),
                available_models: None,
            },
            t0 + 20,
        );
        match &res[0] {
            BridgeCommand::ToolResult { ok, text, .. } => {
                assert!(*ok);
                assert!(text.as_deref().unwrap().contains("- alpha: working"));
            }
            other => panic!("unexpected {other:?}"),
        }

        // Execute `peek`
        let res = engine.handle_host(
            HostMessage::ToolCall {
                id: "c2".into(),
                name: "peek".into(),
                params: json!({ "name": "alpha" }),
                available_models: None,
            },
            t0 + 30,
        );
        match &res[0] {
            BridgeCommand::ToolResult { ok, text, .. } => {
                assert!(*ok);
                let txt = text.as_deref().unwrap();
                assert!(txt.contains("alpha: working") && txt.contains("✓ design") && txt.contains("▸ implement"));
            }
            other => panic!("unexpected {other:?}"),
        }

        // Execute `tell` + `answer` + `ask_user` + `close_question` + `tell_user` + `stop` + `end`
        let tell_res = engine.handle_host(
            HostMessage::ToolCall {
                id: "c3".into(),
                name: "tell".into(),
                params: json!({ "name": "alpha", "message": "check tests" }),
                available_models: None,
            },
            t0 + 40,
        );
        assert!(matches!(&tell_res[0], BridgeCommand::ToolResult { ok: true, .. }));
        assert_eq!(mailbox(&paths, "alpha").len(), 1);

        let ask_res = engine.handle_host(
            HostMessage::ToolCall {
                id: "c4".into(),
                name: "ask_user".into(),
                params: json!({ "question": "Ship v1?", "worker": "alpha", "options": ["Yes", "No"] }),
                available_models: None,
            },
            t0 + 50,
        );
        let qid = match &ask_res[0] {
            BridgeCommand::ToolResult { ok: true, text: Some(t), .. } => {
                t.split(" as ").nth(1).unwrap().split('.').next().unwrap().to_string()
            }
            other => panic!("unexpected {other:?}"),
        };
        let close_res = engine.handle_host(
            HostMessage::ToolCall {
                id: "c5".into(),
                name: "close_question".into(),
                params: json!({ "question_id": qid, "summary": "User said yes" }),
                available_models: None,
            },
            t0 + 60,
        );
        assert!(matches!(&close_res[0], BridgeCommand::ToolResult { ok: true, .. }));
        assert!(read_json::<Question>(&paths.question(&qid)).unwrap().answered.is_some());

        let stop_res = engine.handle_host(
            HostMessage::ToolCall {
                id: "c6".into(),
                name: "stop".into(),
                params: json!({ "name": "alpha" }),
                available_models: None,
            },
            t0 + 70,
        );
        assert!(matches!(&stop_res[0], BridgeCommand::ToolResult { ok: true, .. }));

        // Boss prompt contains guidance, worker table, and catalogue (and RULES.md only if present)
        let bp = boss_prompt(&paths);
        assert!(bp.contains("You are the boss") && !bp.contains("- alpha:"));
        assert!(!bp.contains("RULES.md"));
        let spawn_brief = |p: &Paths| -> String {
            boss_tool_defs(p)
                .into_iter()
                .find(|t| t.name == "spawn")
                .unwrap()
                .parameters["properties"]["brief"]["description"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(!spawn_brief(&paths).contains("RULES.md"));
        std::fs::write(paths.rules(), "# Rules\n").unwrap();
        assert!(boss_prompt(&paths).contains("RULES.md"));
        assert!(spawn_brief(&paths).contains("RULES.md"));
        let ws = boss_workers_section(&paths, t0 + 80);
        assert!(ws.contains("- alpha: working") && !ws.contains(" ago") && !ws.contains('$'));
        assert!(worker_table(&paths, false, t0 + 80).contains("alpha"));
    }

    #[test]
    fn worker_tools_prompt_settled_and_cache_warming_done_flag() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let mut engine = BridgeEngine::new(paths.clone());
        let t0 = 1_700_000_000_000u64;

        let init = engine.handle_host(
            HostMessage::Init {
                pid: std::process::id(),
                ppid: 1,
                uptime_ms: 50,
                env_role: Some("worker".into()),
                env_name: Some("w1".into()),
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("w1".into()),
                columns: None,
            },
            t0,
        );
        match &init[0] {
            BridgeCommand::Ready {
                mode,
                cache_retention,
                tools,
                done_flag,
                ..
            } => {
                assert_eq!(mode, "worker");
                assert!(cache_retention.is_none());
                assert_eq!(tools.len(), 3);
                assert!(!done_flag);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(worker_tool_defs().len(), 3);
        let wp = worker_prompt(&paths, "w1");
        assert!(wp.contains("You are worker \"w1\""));
        assert!(!wp.contains("sleep 600"));
        assert!(!wp.contains("worker-closeout"));
        assert!(!wp.contains("job wait"));
        assert!(wp.contains("Wait on events instead of `sleep`-polling"));

        engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into_owned(),
                session_file: None,
                session_name: Some("w1".into()),
                model: Some("test/m".into()),
                thinking: Some("medium".into()),
                has_ui: true,
                mode: Some("tui".into()),
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: None,
            },
            t0 + 10,
        );

        // Before finished, cache warming query returns done=false
        let cw1 = engine.handle_host(HostMessage::CacheWarmingQuery { id: "q1".into() }, t0 + 20);
        assert_eq!(
            cw1,
            vec![BridgeCommand::CacheWarmingReply {
                id: "q1".into(),
                done: false
            }]
        );

        // Call `report` with milestones and `where`, then `ask_boss`
        let r1 = engine.handle_host(
            HostMessage::ToolCall {
                id: "t1".into(),
                name: "report".into(),
                params: json!({
                    "headline": "step 1 done",
                    "milestones": ["m1", "m2", "m3"],
                    "completed": 1,
                    "where": "~/work"
                }),
                available_models: None,
            },
            t0 + 30,
        );
        assert!(matches!(&r1[0], BridgeCommand::ToolResult { ok: true, .. }));
        let st = read_status(&paths, "w1").unwrap();
        assert_eq!(st.headline, "step 1 done");
        assert_eq!(st.completed, 1);
        assert_eq!(st.where_dir.as_deref(), Some("~/work"));

        // Finish task via `report(finished: true)` then settle -> transitions to Done + emits DoneFlag(true)
        let r2 = engine.handle_host(
            HostMessage::ToolCall {
                id: "t2".into(),
                name: "report".into(),
                params: json!({ "headline": "all delivered", "finished": true }),
                available_models: None,
            },
            t0 + 40,
        );
        assert!(matches!(&r2[0], BridgeCommand::ToolResult { ok: true, text: Some(t), .. } if t.contains("finished")));

        let settled = engine.handle_host(
            HostMessage::AgentSettled {
                aborted: false,
                is_idle: true,
                has_pending: false,
                session_texts: vec![],
            },
            t0 + 50,
        );
        assert!(settled.contains(&BridgeCommand::DoneFlag { done: true }));
        assert_eq!(read_status(&paths, "w1").unwrap().state, State::Done);

        // Cache warming query now returns done=true
        let cw2 = engine.handle_host(HostMessage::CacheWarmingQuery { id: "q2".into() }, t0 + 60);
        assert_eq!(
            cw2,
            vec![BridgeCommand::CacheWarmingReply {
                id: "q2".into(),
                done: true
            }]
        );
    }

    #[test]
    fn receipts_escape_hold_stop_race_and_three_try_drop() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let mut engine = BridgeEngine::new(paths.clone());
        let t0 = 1_700_000_000_000u64;

        engine.handle_host(
            HostMessage::Init {
                pid: std::process::id(),
                ppid: 1,
                uptime_ms: 10,
                env_role: Some("worker".into()),
                env_name: Some("w2".into()),
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("w2".into()),
                columns: None,
            },
            t0,
        );
        engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into_owned(),
                session_file: None,
                session_name: None,
                model: None,
                thinking: None,
                has_ui: true,
                mode: Some("tui".into()),
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: None,
            },
            t0 + 10,
        );

        // Mark worker busy so `deliver` does not set `starting_until`
        engine.handle_host(
            HostMessage::AgentStart {
                cwd: None,
                is_idle: false,
                has_pending: false,
            },
            t0 + 20,
        );

        // Boss sends a message; inbox event delivers it as `[boss] please check`
        let sent = send_msg(
            &paths,
            "w2",
            Msg {
                id: "m_esc".into(),
                ts: t0 + 30,
                from: BOSS.into(),
                kind: MsgKind::Message,
                text: "please check".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let ev = engine.on_inbox_event(t0 + 100);
        assert!(ev.iter().any(|c| matches!(c, BridgeCommand::Deliver { text, .. } if text == "[boss] please check")));
        assert_eq!(read_picked(&paths, "w2").len(), 1);

        // User hits Escape (aborted=true, not perch_abort) -> next pump holds the message & strips editor
        engine.handle_host(
            HostMessage::AgentSettled {
                aborted: true,
                is_idle: true,
                has_pending: false,
                session_texts: vec![],
            },
            t0 + 200,
        );
        let held_cmds = engine.tick(t0 + 450);
        assert!(held_cmds.iter().any(|c| matches!(c, BridgeCommand::UnrestoreEditor { text } if text == "[boss] please check")));
        assert!(held_cmds.iter().any(|c| matches!(c, BridgeCommand::SetStatus { key, text: Some(t) } if key == "perch-mail" && t.contains("1 message held"))));
        assert!(read_picked(&paths, "w2")[0].held.is_some());

        // Next run starts -> held message is re-delivered!
        let start_cmds = engine.handle_host(
            HostMessage::AgentStart {
                cwd: None,
                is_idle: false,
                has_pending: false,
            },
            t0 + 1000,
        );
        assert!(start_cmds.iter().any(|c| matches!(c, BridgeCommand::Deliver { text, .. } if text == "[boss] please check")));

        // User message lands in session -> picked cleared with `landed` receipt
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: "[boss] please check".into(),
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 1100,
        );
        assert!(read_picked(&paths, "w2").is_empty());
        let rec = recent_mail(&paths, "w2", 5);
        assert_eq!(rec[0].id, sent.id);
        assert!(rec[0].landed.is_some());

        // 3-try drop: seed a picked message with tries=3 from a gone pid, pump -> dropped + boss notice
        let stuck = Picked {
            msg: Msg {
                id: "m_stuck".into(),
                ts: t0 + 2000,
                from: BOSS.into(),
                kind: MsgKind::Message,
                text: "never landed".into(),
                ..Default::default()
            },
            picked_at: Some(t0 + 2000),
            pid: Some(1),
            expect: Some("[boss] never landed".into()),
            tries: Some(3),
            held: None,
        };
        perch_core::store::hold_picked(&paths, "w2", &stuck).unwrap();
        engine.handle_host(
            HostMessage::AgentSettled {
                aborted: false,
                is_idle: true,
                has_pending: false,
                session_texts: vec![],
            },
            t0 + 10_000,
        );
        let _ = engine.tick(t0 + 20_000);
        assert!(read_picked(&paths, "w2").is_empty());
        assert!(mailbox(&paths, BOSS)
            .iter()
            .any(|m| m.kind == MsgKind::Notice && m.text.contains("m_stuck") && m.text.contains("3 times")));
    }

    #[test]
    fn dormant_announces_presence_and_adopts_in_place() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let mut engine = BridgeEngine::new(paths.clone());
        let pid = std::process::id();
        let t0 = 1_700_000_000_000u64;

        let init = engine.handle_host(
            HostMessage::Init {
                pid,
                ppid: 1, // not pi
                uptime_ms: 100,
                env_role: None,
                env_name: None,
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("my-session".into()),
                columns: None,
            },
            t0,
        );
        assert!(matches!(&init[0], BridgeCommand::Ready { mode, .. } if mode == "dormant"));

        engine.handle_host(
            HostMessage::SessionStart {
                cwd: "/tmp/work".into(),
                session_file: Some("/tmp/s.jsonl".into()),
                session_name: Some("my-session".into()),
                model: Some("test/model".into()),
                thinking: Some("low".into()),
                has_ui: true,
                mode: Some("tui".into()),
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: None,
            },
            t0 + 10,
        );
        let pres = read_json::<Presence>(&paths.presence(pid)).unwrap();
        assert_eq!(pres.tmux.as_deref(), Some("my-session"));
        assert_eq!(pres.cwd, "/tmp/work");

        // Dashboard writes adopt/<pid>.json
        write_json(
            &paths.adopt(pid),
            &AdoptTrigger {
                name: "adopted-w".into(),
            },
        )
        .unwrap();
        let cmds = engine.tick(t0 + 3500);
        assert!(cmds.iter().any(|c| matches!(c, BridgeCommand::AdoptAsWorker { name, tools, .. } if name == "adopted-w" && tools.len() == 3)));
        assert!(cmds.iter().any(|c| matches!(c, BridgeCommand::Deliver { text, .. } if text.contains("put this session under perch as worker \"adopted-w\""))));
        assert!(!paths.presence(pid).exists());
        assert!(!paths.adopt(pid).exists());
        assert!(read_status(&paths, "adopted-w").is_some());
    }

    #[test]
    fn late_mail_reports_once_and_chat_bridge_logs_replies() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let t0 = 1_700_000_000_000u64;

        let w = sample_worker_status("slow-w", State::Working, std::process::id(), t0);
        write_json(&paths.status("slow-w"), &w).unwrap();
        send_msg(
            &paths,
            "slow-w",
            Msg {
                id: "m_late1".into(),
                ts: t0 - 15 * 60_000,
                from: BOSS.into(),
                kind: MsgKind::Message,
                text: "please check status".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let first = late_mail(&paths, t0);
        assert!(first.contains("m_late1") && first.contains("slow-w"));
        // Second call deduplicates via agents/boss/late.json
        assert!(late_mail(&paths, t0 + 1000).is_empty());

        // Boss chat bridge logs user terminal message and boss reply
        let mut engine = BridgeEngine::new(paths.clone());
        engine.handle_host(
            HostMessage::Init {
                pid: std::process::id(),
                ppid: 1,
                uptime_ms: 10,
                env_role: Some("boss".into()),
                env_name: None,
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("boss".into()),
                columns: None,
            },
            t0,
        );
        engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into_owned(),
                session_file: None,
                session_name: None,
                model: None,
                thinking: None,
                has_ui: false,
                mode: None,
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: None,
            },
            t0 + 10,
        );
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: "hello from terminal".into(),
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 20,
        );
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "hello back!".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.01,
                total_tokens: 100,
                context_usage: None,
                branch: vec![],
            },
            t0 + 30,
        );
        let lines: Vec<ChatLine> = read_jsonl(&paths.chat(), None);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].from, "user");
        assert_eq!(lines[0].via.as_deref(), Some("terminal"));
        assert_eq!(lines[1].from, "boss");
        assert_eq!(lines[1].text, "hello back!");
    }

    #[test]
    fn worker_stop_does_not_hold_session_scan_dedups_and_recovery_note_fires() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let t0 = now_ms();

        // Seed a previous dead status so worker gets a recovery note after 1500ms
        let mut prev = sample_worker_status("w3", State::Dead, 1, t0 - 10_000);
        prev.error = Some("the out-of-memory killer killed it".into());
        write_json(&paths.status("w3"), &prev).unwrap();

        let mut engine = BridgeEngine::new(paths.clone());
        engine.handle_host(
            HostMessage::Init {
                pid: std::process::id(),
                ppid: 1,
                uptime_ms: 10,
                env_role: Some("worker".into()),
                env_name: Some("w3".into()),
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("w3".into()),
                columns: None,
            },
            t0,
        );
        engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into_owned(),
                session_file: None,
                session_name: None,
                model: None,
                thinking: None,
                has_ui: true,
                mode: Some("tui".into()),
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: None,
            },
            t0 + 10,
        );

        // Recovery note fires at +1510ms
        let rec_cmds = engine.tick(t0 + 1600);
        assert!(rec_cmds
            .iter()
            .any(|c| matches!(c, BridgeCommand::Deliver { text, .. } if text.contains("out-of-memory killer"))));

        // Worker asks boss -> pending updated & state becomes Asking on settle
        engine.handle_host(
            HostMessage::AgentStart {
                cwd: None,
                is_idle: false,
                has_pending: false,
            },
            t0 + 1700,
        );
        let ask = engine.handle_host(
            HostMessage::ToolCall {
                id: "a1".into(),
                name: "ask_boss".into(),
                params: json!({ "question": "Which API?", "context": "A or B" }),
                available_models: None,
            },
            t0 + 1800,
        );
        let qref = match &ask[0] {
            BridgeCommand::ToolResult { ok: true, text: Some(t), .. } => {
                t.split(" as ").nth(1).unwrap().split('.').next().unwrap().to_string()
            }
            other => panic!("unexpected {other:?}"),
        };
        engine.handle_host(
            HostMessage::AgentSettled {
                aborted: false,
                is_idle: true,
                has_pending: false,
                session_texts: vec![],
            },
            t0 + 1900,
        );
        assert_eq!(read_status(&paths, "w3").unwrap().state, State::Asking);
        assert_eq!(read_status(&paths, "w3").unwrap().pending, vec![qref.clone()]);

        // Boss sends a tell while worker is busy, then boss sends stop -> stop aborts WITHOUT holding tell
        engine.handle_host(
            HostMessage::AgentStart {
                cwd: None,
                is_idle: false,
                has_pending: false,
            },
            t0 + 2000,
        );
        send_msg(
            &paths,
            "w3",
            Msg {
                id: "m_tell_stop".into(),
                ts: t0 + 2010,
                from: BOSS.into(),
                kind: MsgKind::Message,
                text: "urgent pivot".into(),
                urgent: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = engine.on_inbox_event(t0 + 2050);

        send_msg(
            &paths,
            "w3",
            Msg {
                id: "m_stop1".into(),
                ts: t0 + 2060,
                from: BOSS.into(),
                kind: MsgKind::Stop,
                ..Default::default()
            },
        )
        .unwrap();
        let stop_cmds = engine.on_inbox_event(t0 + 2100);
        assert!(stop_cmds.contains(&BridgeCommand::Abort));

        // Pi settles as aborted -> perch_abort was true so tell is NOT held; it re-delivers on +200ms pump!
        engine.handle_host(
            HostMessage::AgentSettled {
                aborted: true,
                is_idle: true,
                has_pending: false,
                session_texts: vec![],
            },
            t0 + 2200,
        );
        let redeliver = engine.tick(t0 + 2450);
        assert!(redeliver
            .iter()
            .any(|c| matches!(c, BridgeCommand::Deliver { text, .. } if text == "[boss] urgent pivot")));
        assert!(read_picked(&paths, "w3")[0].held.is_none());
        // Mark `m_tell_stop` as landed so `picked/` is empty before testing session-scan dedup
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: "[boss] urgent pivot".into(),
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 2500,
        );
        assert!(read_picked(&paths, "w3").is_empty());

        // Session scan dedup: pretend pi crashed and restarted, and session_texts already contains the text
        let dup = Picked {
            msg: Msg {
                id: "m_dup".into(),
                ts: t0 + 3000,
                from: BOSS.into(),
                kind: MsgKind::Message,
                text: "already there".into(),
                ..Default::default()
            },
            picked_at: Some(t0 + 3000),
            pid: Some(1),
            expect: Some("[boss] already there".into()),
            tries: Some(1),
            held: None,
        };
        perch_core::store::hold_picked(&paths, "w3", &dup).unwrap();
        engine.handle_host(
            HostMessage::AgentSettled {
                aborted: false,
                is_idle: true,
                has_pending: false,
                session_texts: vec![crate::protocol::SessionText { ts: 0, text: "[boss] already there".into() }],
            },
            t0 + 10_000,
        );
        let dedup_cmds = engine.tick(t0 + 12_500);
        assert!(!dedup_cmds
            .iter()
            .any(|c| matches!(c, BridgeCommand::Deliver { text, .. } if text == "[boss] already there")));
        assert!(read_picked(&paths, "w3").iter().all(|m| m.msg.id != "m_dup"));
    }

    #[test]
    fn stop_held_while_own_job_or_subagent_runs() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("perch"));
        let jobs = tmp.path().join("jobs");
        let t0 = 1_700_000_000_000u64;
        let mut engine = BridgeEngine::new(paths.clone());
        engine.handle_host(
            HostMessage::Init {
                pid: std::process::id(),
                ppid: 1,
                uptime_ms: 10,
                env_role: Some("worker".into()),
                env_name: Some("hw".into()),
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("hw".into()),
                columns: None,
            },
            t0,
        );
        engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into_owned(),
                session_file: None,
                session_name: None,
                model: None,
                thinking: None,
                has_ui: false,
                mode: None,
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: None,
            },
            t0 + 10,
        );
        if let engine::EngineMode::Active { agent: engine::Agent::Worker(w), .. } = &mut engine.mode {
            w.dirs = Some(perch_core::background::Dirs { subagent_runs: tmp.path().join("runs"), job_state: jobs.clone(), job_units: None });
        }
        let job = |state: &str| {
            std::fs::create_dir_all(jobs.join("hw-gate")).unwrap();
            std::fs::write(jobs.join("hw-gate/meta"), format!("name=gate\nagent=hw\nunit=\nnotify=1\nstate={state}\n")).unwrap();
        };
        let turn = |e: &mut BridgeEngine, text: &str, at: u64| {
            e.handle_host(HostMessage::AgentStart { cwd: None, is_idle: false, has_pending: false }, at);
            e.handle_host(
                HostMessage::MessageEnd {
                    role: "assistant".into(),
                    text: text.into(),
                    images: vec![],
                    stop_reason: Some("stop".into()),
                    error_message: None,
                    cost_total: 0.0,
                    total_tokens: 0,
                    context_usage: None,
                    branch: vec![],
                },
                at + 1,
            );
            e.handle_host(HostMessage::AgentSettled { aborted: false, is_idle: true, has_pending: false, session_texts: vec![] }, at + 2)
        };
        let stops = || {
            perch_core::store::message_files(&paths.inbox(BOSS))
                .into_iter()
                .filter_map(|f| read_json::<Msg>(&paths.inbox(BOSS).join(f)))
                .filter(|m| m.kind == MsgKind::Settled)
                .collect::<Vec<_>>()
        };
        let clear = || {
            for f in perch_core::store::message_files(&paths.inbox(BOSS)) {
                std::fs::remove_file(paths.inbox(BOSS).join(f)).unwrap();
            }
        };

        // 1. Its own job runs: no stop; once the job ended and no turn came within the grace, it is sent.
        job("running");
        turn(&mut engine, "Started the gate.", t0 + 100);
        assert!(stops().is_empty(), "held while its job runs");
        engine.tick(t0 + 30_000);
        assert!(stops().is_empty());
        job("finished");
        engine.tick(t0 + 60_000);
        engine.tick(t0 + 150_000);
        assert!(stops().is_empty(), "the finish message has 120 s to wake it");
        engine.tick(t0 + 200_000);
        let s = stops();
        assert_eq!(s.len(), 1, "sent: still idle after its job ended");
        let meta = s[0].meta.clone().unwrap();
        assert_eq!(meta["noProgress"], 1);
        assert_eq!(meta["heldMin"], 3);
        clear();

        // 2. The finish message starts a turn: the held stop is dropped and noProgress did not grow.
        job("running");
        turn(&mut engine, "Gate restarted.", t0 + 300_000);
        assert!(stops().is_empty());
        job("finished");
        turn(&mut engine, "Gate green, next step.", t0 + 320_000);
        engine.tick(t0 + 900_000);
        let s = stops();
        assert_eq!(s.len(), 1, "the job's turn dropped the held stop; only the new one");
        assert_eq!(s[0].meta.as_ref().unwrap()["noProgress"], 2, "the held stop was not counted");
        assert!(s[0].text.contains("Gate green"));
        clear();

        // 3. Waiting on the boss while a job runs: sent at once.
        job("running");
        turn(&mut engine, "Build is ready. Waiting for your go.", t0 + 1_000_000);
        assert_eq!(stops().len(), 1);
        clear();
        job("finished");

        // 4. Only says it waits on a finish message (e.g. a job on another machine): held up to an hour.
        turn(&mut engine, "Started it on the node; I'll continue when its finish message arrives.", t0 + 2_000_000);
        engine.tick(t0 + 2_000_000 + 59 * 60_000);
        assert!(stops().is_empty());
        engine.tick(t0 + 2_000_000 + 61 * 60_000);
        assert_eq!(stops().len(), 1);
        clear();

        // 5. Nothing running and no such words: sent at once.
        turn(&mut engine, "Done with step 2 of 5.", t0 + 9_000_000);
        assert_eq!(stops().len(), 1);
    }

    #[test]
    fn boss_settings_requests_model_refresh_and_models_update_rewrites_file() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let mut engine = BridgeEngine::new(paths.clone());
        let t0 = 1_700_000_000_000u64;
        engine.handle_host(
            HostMessage::Init {
                pid: 42,
                ppid: 1,
                uptime_ms: 100,
                env_role: Some("boss".into()),
                env_name: None,
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("boss".into()),
                columns: Some(100),
            },
            t0,
        );
        let mk = |provider: &str, name: &str| AvailableModel {
            id: format!("{provider}/{name}"),
            provider: provider.into(),
            name: name.into(),
            reasoning: true,
            thinking: vec!["off".into(), "high".into()],
            context_window: Some(1_000_000),
        };
        engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into(),
                session_file: Some(tmp.path().join("boss.jsonl").to_string_lossy().into()),
                session_name: None,
                model: Some("anthropic/claude-opus-5-5".into()),
                thinking: Some("high".into()),
                has_ui: true,
                mode: Some("tui".into()),
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![mk("provider-a", "model-fast")],
                columns: Some(100),
            },
            t0 + 1,
        );

        let before: ModelsFile = read_json(&paths.models()).unwrap();
        assert_eq!(before.models.len(), 1);
        assert_eq!(before.models[0].id, "provider-a/model-fast");

        send_msg(&paths, BOSS, Msg::new("user", MsgKind::Settings, String::new())).unwrap();
        let cmds = engine.on_inbox_event(t0 + 500);
        assert!(
            cmds.iter().any(|c| matches!(c, BridgeCommand::RefreshModels)),
            "Settings message must ask host to refresh models: {cmds:?}"
        );

        engine.handle_host(
            HostMessage::ModelsUpdate {
                available_models: vec![mk("provider-b", "model-pro")],
            },
            t0 + 600,
        );
        let after: ModelsFile = read_json(&paths.models()).unwrap();
        assert_eq!(after.models.len(), 1);
        assert_eq!(after.models[0].id, "provider-b/model-pro");
        assert_eq!(after.updated, t0 + 600);
    }

    #[test]
    fn redelivers_unaddressed_mid_turn_boss_message_once() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("perch"));
        let t0 = 1_700_000_000_000u64;
        let mut engine = BridgeEngine::new(paths.clone());
        engine.handle_host(
            HostMessage::Init {
                pid: std::process::id(),
                ppid: 1,
                uptime_ms: 10,
                env_role: Some("worker".into()),
                env_name: Some("nw".into()),
                env_dormant: None,
                recalled_role: None,
                tmux_session: Some("nw".into()),
                columns: None,
            },
            t0,
        );
        engine.handle_host(
            HostMessage::SessionStart {
                cwd: tmp.path().to_string_lossy().into_owned(),
                session_file: None,
                session_name: None,
                model: None,
                thinking: None,
                has_ui: false,
                mode: None,
                context_usage: None,
                entries: vec![],
                branch: vec![],
                available_models: vec![],
                columns: None,
            },
            t0 + 10,
        );
        let boss_msgs = || {
            perch_core::store::message_files(&paths.inbox(BOSS))
                .into_iter()
                .filter_map(|f| read_json::<Msg>(&paths.inbox(BOSS).join(f)))
                .collect::<Vec<_>>()
        };
        let clear_boss = || {
            for f in perch_core::store::message_files(&paths.inbox(BOSS)) {
                std::fs::remove_file(paths.inbox(BOSS).join(f)).unwrap();
            }
        };
        let delivered_texts = |cmds: &[BridgeCommand]| -> Vec<String> {
            cmds.iter()
                .filter_map(|c| match c {
                    BridgeCommand::Deliver { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };

        // 1. Mid-turn Answer lands while worker is busy, then worker stops claiming it waits on boss GO.
        engine.handle_host(HostMessage::AgentStart { cwd: None, is_idle: false, has_pending: false }, t0 + 100);
        let ans = Msg {
            id: "m_ans1".into(),
            ref_id: Some("q123".into()),
            ..Msg::new(BOSS, MsgKind::Answer, "GO for step 1 immediately")
        };
        send_msg(&paths, "nw", ans).unwrap();
        let d = engine.on_inbox_event(t0 + 120);
        assert_eq!(delivered_texts(&d), vec!["[boss answers q123] GO for step 1 immediately"]);
        // Answer lands in session mid-turn.
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: "[boss answers q123] GO for step 1 immediately".into(),
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 130,
        );
        // Worker finishes turn still saying it waits on boss GO (q123).
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "Waiting on boss GO (`q123`) before starting step 1.".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 140,
        );
        let settle_cmds = engine.handle_host(
            HostMessage::AgentSettled { aborted: false, is_idle: true, has_pending: false, session_texts: vec![] },
            t0 + 150,
        );
        let redel = delivered_texts(&settle_cmds);
        assert_eq!(redel.len(), 1, "unaddressed mid-turn answer should be re-delivered once: {redel:?}");
        assert!(redel[0].contains("[boss answers q123] GO for step 1 immediately"));
        assert!(boss_msgs().is_empty(), "premature stopped notice must be suppressed on re-delivery");
        let log = std::fs::read_to_string(paths.inbox_log("nw")).unwrap();
        assert!(log.contains("\"state\":\"redelivered\""), "inbox.log should record redelivered receipt");

        // Idempotent: if the re-delivered run starts and ends with the exact same waiting text,
        // it must NOT re-deliver again and MUST notify the boss.
        engine.handle_host(HostMessage::AgentStart { cwd: None, is_idle: false, has_pending: false }, t0 + 200);
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "Waiting on boss GO (`q123`) before starting step 1.".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 210,
        );
        let settle_cmds2 = engine.handle_host(
            HostMessage::AgentSettled { aborted: false, is_idle: true, has_pending: false, session_texts: vec![] },
            t0 + 220,
        );
        assert!(delivered_texts(&settle_cmds2).is_empty(), "must not loop or re-deliver twice");
        assert!(boss_msgs().iter().any(|m| m.kind == MsgKind::Settled), "boss gets settled on 2nd stop");
        clear_boss();

        // 2. Addressed mid-turn Answer: worker acts on it and stops normally -> NO re-delivery.
        engine.handle_host(HostMessage::AgentStart { cwd: None, is_idle: false, has_pending: false }, t0 + 300);
        let ans2 = Msg {
            id: "m_ans2".into(),
            ref_id: Some("q456".into()),
            ..Msg::new(BOSS, MsgKind::Answer, "GO for step 2")
        };
        send_msg(&paths, "nw", ans2).unwrap();
        engine.on_inbox_event(t0 + 310);
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: "[boss answers q456] GO for step 2".into(),
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 320,
        );
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "Step 2 executed and verified green.".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 330,
        );
        let settle_ok = engine.handle_host(
            HostMessage::AgentSettled { aborted: false, is_idle: true, has_pending: false, session_texts: vec![] },
            t0 + 340,
        );
        assert!(delivered_texts(&settle_ok).is_empty(), "addressed answer must not be re-delivered");
        assert!(boss_msgs().iter().any(|m| m.kind == MsgKind::Settled));
        clear_boss();

        // 3. Mid-turn boss tell lands after report(finished: true) -> re-delivered once, Done held back.
        engine.handle_host(HostMessage::AgentStart { cwd: None, is_idle: false, has_pending: false }, t0 + 400);
        engine.handle_host(
            HostMessage::ToolCall {
                id: "tc_fin".into(),
                name: "report".into(),
                params: serde_json::json!({ "headline": "All done", "finished": true }),
                available_models: None,
            },
            t0 + 410,
        );
        let tell = Msg {
            id: "m_tell_fin".into(),
            ..Msg::new(BOSS, MsgKind::Message, "Priority override: investigate wakeword regression first")
        };
        send_msg(&paths, "nw", tell).unwrap();
        engine.on_inbox_event(t0 + 420);
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: "[boss] Priority override: investigate wakeword regression first".into(),
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 430,
        );
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "Deploy complete and all checks passed.".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 440,
        );
        let settle_fin = engine.handle_host(
            HostMessage::AgentSettled { aborted: false, is_idle: true, has_pending: false, session_texts: vec![] },
            t0 + 450,
        );
        let redel_fin = delivered_texts(&settle_fin);
        assert_eq!(redel_fin.len(), 1, "unaddressed tell before finished must re-deliver once");
        assert!(redel_fin[0].contains("Priority override: investigate wakeword regression first"));
        assert!(boss_msgs().is_empty(), "premature Done must be suppressed on re-delivery");

        // 4. Short mid-turn tell on normal stop (like e2e_delivery "first while busy") -> NO re-delivery.
        engine.handle_host(HostMessage::AgentStart { cwd: None, is_idle: false, has_pending: false }, t0 + 500);
        let short_tell = Msg {
            id: "m_short".into(),
            ..Msg::new(BOSS, MsgKind::Message, "first while busy")
        };
        send_msg(&paths, "nw", short_tell).unwrap();
        engine.on_inbox_event(t0 + 510);
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: "[boss] first while busy".into(),
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 520,
        );
        engine.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "ok".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 530,
        );
        let settle_short = engine.handle_host(
            HostMessage::AgentSettled { aborted: false, is_idle: true, has_pending: false, session_texts: vec![] },
            t0 + 540,
        );
        assert!(delivered_texts(&settle_short).is_empty(), "short normal mid-turn tell must not re-deliver");
    }

    #[test]
    fn direct_review_message_delivers_with_image_and_boss_fyi_is_passive() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        std::fs::create_dir_all(paths.media_dir()).unwrap();
        let img = paths.media("review-abc-0.png");
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&[2u8; 32]);
        std::fs::write(&img, png).unwrap();

        let t0 = 1_700_000_000_000u64;
        let start = |role: &str, name: &str| {
            let mut eng = BridgeEngine::new(paths.clone());
            eng.handle_host(
                HostMessage::Init {
                    pid: std::process::id(),
                    ppid: 1,
                    uptime_ms: 10,
                    env_role: Some(role.into()),
                    env_name: Some(name.into()),
                    env_dormant: None,
                    recalled_role: None,
                    tmux_session: Some(name.into()),
                    columns: None,
                },
                t0,
            );
            eng.handle_host(
                HostMessage::SessionStart {
                    cwd: tmp.path().to_string_lossy().into_owned(),
                    session_file: None,
                    session_name: None,
                    model: None,
                    thinking: None,
                    has_ui: false,
                    mode: None,
                    context_usage: None,
                    entries: vec![],
                    branch: vec![],
                    available_models: vec![],
                    columns: None,
                },
                t0 + 10,
            );
            eng
        };

        // 1) Worker receives MsgKind::Message with from="user" -> [perch] prefix + inline image
        let mut worker = start("worker", "w-rev");
        send_msg(
            &paths,
            "w-rev",
            Msg {
                id: "review-abc-0".into(),
                ts: t0 + 20,
                from: "user".into(),
                kind: MsgKind::Message,
                text: "Direct media review feedback from Alice: brighten rim light".into(),
                images: Some(vec![img.to_string_lossy().into_owned()]),
                ..Default::default()
            },
        )
        .unwrap();
        let cmds = worker.tick(t0 + 2000);
        let delivered = cmds.iter().find_map(|c| match c {
            BridgeCommand::Deliver { text, images, .. } => Some((text.clone(), images.len())),
            _ => None,
        });
        let (dtext, nimgs) = delivered.expect("worker delivered direct review message");
        assert!(dtext.starts_with("[perch] Direct media review feedback"), "{dtext}");
        assert_eq!(nimgs, 1, "inline review image must be attached");

        // 2) Boss receives one-line Notice FYI -> delivered as [perch], NOT user_waiting (no chat post)
        let mut boss = start("boss", BOSS);
        send_msg(
            &paths,
            BOSS,
            Msg {
                id: "review-fyi-abc-0".into(),
                ts: t0 + 20,
                from: "perch".into(),
                kind: MsgKind::Notice,
                text: "review feedback from Alice for w-rev delivered directly: 'brighten rim light' — FYI only, no action needed.".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let bcmds = boss.tick(t0 + 2000);
        let btext = bcmds
            .iter()
            .find_map(|c| match c {
                BridgeCommand::Deliver { text, urgent, .. } => Some((text.clone(), *urgent)),
                _ => None,
            })
            .expect("boss delivered FYI");
        assert!(btext.0.starts_with("[perch] review feedback from Alice for w-rev delivered directly:"));
        assert!(!btext.1, "FYI must not be urgent");
        boss.handle_host(
            HostMessage::MessageEnd {
                role: "user".into(),
                text: btext.0,
                images: vec![],
                stop_reason: None,
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 2100,
        );
        boss.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "Noted.".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 2200,
        );
        assert!(!paths.chat().exists(), "boss ack to review FYI must not be posted to user chat");
    }

    #[test]
    fn routine_worker_self_ends_quiet_vs_escalating_and_archives_immediately() {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths::new(td.path());
        let t0 = now_ms();

        let start_routine = |name: &str, pid: u32, ts: u64| {
            let mut init = sample_worker_status(name, State::Idle, pid, ts);
            init.routine = Some(true);
            write_json(&paths.status(name), &init).unwrap();

            let mut eng = BridgeEngine::new(paths.clone());
            eng.handle_host(
                HostMessage::Init {
                    pid,
                    ppid: 1,
                    uptime_ms: 50,
                    env_role: Some("worker".into()),
                    env_name: Some(name.into()),
                    env_dormant: None,
                    recalled_role: None,
                    tmux_session: Some(name.into()),
                    columns: None,
                },
                ts,
            );
            eng.handle_host(
                HostMessage::SessionStart {
                    cwd: td.path().to_string_lossy().into_owned(),
                    session_file: None,
                    session_name: Some(name.into()),
                    model: Some("test/m".into()),
                    thinking: Some("max".into()),
                    has_ui: false,
                    mode: None,
                    context_usage: None,
                    entries: vec![],
                    branch: vec![],
                    available_models: vec![],
                    columns: None,
                },
                ts + 10,
            );
            eng
        };

        // Case 1: quiet routine finish -> no boss wake, State::Stopped, Shutdown, immediate archive.
        let mut quiet_w = start_routine("site-check-1201-0830", 1234, t0);
        let cmds = quiet_w.handle_host(
            HostMessage::ToolCall {
                id: "c1".into(),
                name: "report".into(),
                params: json!({
                    "headline": "Daily check quiet: all green",
                    "finished": true,
                    "quiet": true
                }),
                available_models: None,
            },
            t0 + 20,
        );
        assert!(matches!(&cmds[0], BridgeCommand::ToolResult { ok: true, .. }));
        quiet_w.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "All checks green.".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 25,
        );
        let settle_cmds = quiet_w.handle_host(
            HostMessage::AgentSettled {
                aborted: false,
                is_idle: true,
                has_pending: false,
                session_texts: vec![],
            },
            t0 + 30,
        );
        assert!(
            settle_cmds.iter().any(|c| matches!(c, BridgeCommand::Shutdown)),
            "quiet routine must emit Shutdown: {settle_cmds:?}"
        );
        assert!(
            mailbox(&paths, BOSS).is_empty(),
            "quiet routine must NOT wake boss"
        );
        let st = read_status(&paths, "site-check-1201-0830").unwrap();
        assert_eq!(st.state, State::Stopped);
        assert_eq!(st.routine, Some(true));
        assert!(paths.end_intent("site-check-1201-0830").exists());
        assert!(
            perch_core::store::is_archived_after(&st, &[], t0 + 31, 86_400_000),
            "finished routine worker must archive immediately"
        );

        // Case 2: escalating routine finish (quiet: false) -> wakes boss AND self-ends cleanly.
        let mut loud_w = start_routine("site-check-1201-1730", 1235, t0 + 100);
        loud_w.handle_host(
            HostMessage::ToolCall {
                id: "c2".into(),
                name: "report".into(),
                params: json!({
                    "headline": "Site alert: domain expires in 2 days",
                    "finished": true,
                    "quiet": false
                }),
                available_models: None,
            },
            t0 + 110,
        );
        loud_w.handle_host(
            HostMessage::MessageEnd {
                role: "assistant".into(),
                text: "P0: example.com expires in <48h.".into(),
                images: vec![],
                stop_reason: Some("stop".into()),
                error_message: None,
                cost_total: 0.0,
                total_tokens: 0,
                context_usage: None,
                branch: vec![],
            },
            t0 + 115,
        );
        let loud_cmds = loud_w.handle_host(
            HostMessage::AgentSettled {
                aborted: false,
                is_idle: true,
                has_pending: false,
                session_texts: vec![],
            },
            t0 + 120,
        );
        assert!(loud_cmds.iter().any(|c| matches!(c, BridgeCommand::Shutdown)));
        let boss_msgs = mailbox(&paths, BOSS);
        assert_eq!(boss_msgs.len(), 1);
        assert_eq!(boss_msgs[0].kind, MsgKind::Done);
        assert!(boss_msgs[0].text.contains("domain expires"));
        let st2 = read_status(&paths, "site-check-1201-1730").unwrap();
        assert_eq!(st2.state, State::Stopped);
        assert!(perch_core::store::is_archived_after(&st2, &[], t0 + 121, 86_400_000));
    }

}

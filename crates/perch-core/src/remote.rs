//! Device-side handler for `perch remote <op>`, invoked over SSH by the boss's machine.
//! Ops: `hello`, `sync`, `launch`, `resume <name>`, `kill <session>`, `history <session>`.

use crate::dead::{hostname, mark_dead};
use crate::fs_util::{is_running, read_json, read_text, write_text};
use crate::launch::{launch, resume, LaunchOptions};
use crate::node::{app_build_ts, app_version_cached, host_arch, write_synced_files, Hello};
use crate::paths::Paths;
use crate::store::{
    is_valid_name, list_agents, load_settings, message_files, read_picked, read_status, send_msg,
};
use crate::tmux::{capture_pane, has_session, kill_session, sessions};
use perch_types::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentReport {
    pub status: Status,
    pub running: bool,
    pub tmux: bool,
    pub picked: Vec<Picked>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRequest {
    #[serde(default)]
    pub msgs: BTreeMap<String, Vec<Msg>>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub ack: Vec<String>,
    #[serde(default)]
    pub schedule_ack: Vec<String>,
    #[serde(default)]
    pub schedules: Option<Vec<ScheduleEntry>>,
    #[serde(default)]
    pub review_ack: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteLaunchRequest {
    pub name: String,
    pub choice: ModelChoice,
    pub brief: String,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub identity: Option<Identity>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub routine: bool,
}

pub fn remote_hello(paths: &Paths) -> Hello {
    let resolved = fs::canonicalize(&paths.root).unwrap_or_else(|_| paths.root.clone());
    let arch = host_arch();
    Hello {
        home: resolved.to_string_lossy().into_owned(),
        host: hostname(),
        // Cached in node/: `perch remote sync` is a fresh process every 2 s (see app_version_cached).
        version: app_version_cached(Some(&paths.node_dir().join("version.cache")), None, Some(&arch)),
        arch,
        build_ts: app_build_ts(None),
    }
}

/// Check whether message `id` is already queued in inbox, picked, or logged.
fn msg_presence(paths: &Paths, name: &str, id: &str, log: &str) -> Option<&'static str> {
    let suffix = format!("-{id}.json");
    let rd = fs::read_dir(paths.inbox(name)).into_iter().flatten().flatten();
    if rd.into_iter().any(|e| e.file_name().to_string_lossy().ends_with(&suffix)) {
        return Some("queued");
    }
    if paths.picked(name).join(format!("{id}.json")).exists()
        || log.contains(&format!("\"id\":\"{id}\""))
    {
        return Some("taken");
    }
    None
}

pub fn remote_sync(paths: &Paths, req: SyncRequest, hw: Option<Hw>) -> serde_json::Value {
    write_synced_files(paths, &req.files);

    // Mark dead agents on this node; death notices go into boss outbox.
    let all_names = list_agents(paths);
    // A worker ended because its work was finished needs no notice: its status says stopped.
    for d in mark_dead(paths, |_| false, &all_names).into_iter().filter(|d| !d.auto_ended) {
        let mut meta = serde_json::Map::new();
        meta.insert("dead".into(), serde_json::Value::String(d.reason));
        let msg = Msg {
            from: d.name,
            kind: MsgKind::Error,
            text: d.notice,
            meta: Some(meta),
            ..Default::default()
        };
        let _ = send_msg(paths, BOSS, msg);
    }

    let _ = crate::scopes::stop_ended_scopes(paths, &all_names, crate::fs_util::now_ms());
    let dirs = crate::background::Dirs::from_env();
    let stalls = crate::stall::check_stalls(paths, &dirs, |_| false, &all_names, crate::fs_util::now_ms());
    crate::stall::emit_stall_alerts(paths, &stalls);
    // This node's copies of chat uploads: archived like the host's, at most hourly.
    for line in crate::uploads::archive_now(paths, &[]) {
        eprintln!("perch remote sync: {line}");
    }
    let _ = crate::review_feedback::sweep_orphaned_now(paths);

    let mut taken: Vec<String> = Vec::new();
    for (name, msgs) in req.msgs {
        if !is_valid_name(&name) || name == BOSS {
            continue;
        }
        let log = read_text(&paths.inbox_log(&name)).unwrap_or_default();
        for m in msgs.into_iter().filter(|m| !m.id.is_empty()) {
            match msg_presence(paths, &name, &m.id, &log) {
                Some("taken") => taken.push(m.id),
                Some(_) => {}
                None => {
                    let _ = send_msg(paths, &name, m);
                }
            }
        }
    }

    // Drain acked boss outbox messages and return remaining ones.
    let box_dir = paths.inbox(BOSS);
    let ack: HashSet<String> = req.ack.into_iter().collect();
    let mut outbox: Vec<Msg> = Vec::new();
    for f in message_files(&box_dir) {
        let file = box_dir.join(&f);
        let Some(m) = read_json::<Msg>(&file).filter(|m| !m.id.is_empty()) else {
            continue;
        };
        if ack.contains(&m.id) {
            let _ = fs::remove_file(&file);
        } else {
            outbox.push(m);
        }
    }

    let mut agents: BTreeMap<String, AgentReport> = BTreeMap::new();
    for name in list_agents(paths).into_iter().filter(|n| n != BOSS) {
        let Some(status) = read_status(paths, &name) else {
            continue;
        };
        let report = AgentReport {
            running: is_running(status.pid, status.started),
            tmux: has_session(status.tmux.as_deref().unwrap_or(&name)),
            picked: read_picked(paths, &name),
            exit: read_json(&paths.exit_info(&name)),
            status,
        };
        agents.insert(name, report);
    }

    if let Some(ref scheds) = req.schedules {
        crate::schedule::node_write_mirror(paths, scheds);
    }
    let sched_ack: HashSet<String> = req.schedule_ack.into_iter().collect();
    let schedule_ops = crate::schedule::node_drain_acked(paths, &sched_ack);

    let rev_ack: HashSet<String> = req.review_ack.into_iter().collect();
    crate::reviews::node_ack_reviews(paths, &rev_ack);
    let node_reviews: Vec<serde_json::Value> = crate::reviews::node_pending_reviews(paths)
        .into_iter()
        .map(|(slot, id)| serde_json::json!({ "slot": slot, "id": id }))
        .collect();

    let h = remote_hello(paths);
    let sess_names: Vec<String> = sessions().into_iter().map(|s| s.name).collect();
    serde_json::json!({
        "ok": true,
        "home": h.home,
        "host": h.host,
        "version": h.version,
        "arch": h.arch,
        "buildTs": h.build_ts,
        "agents": agents,
        "sessions": sess_names,
        "taken": taken,
        "outbox": outbox,
        "scheduleOps": schedule_ops,
        "reviews": node_reviews,
        "hw": hw,
    })
}

pub fn remote_launch(paths: &Paths, req: RemoteLaunchRequest) -> Result<serde_json::Value, String> {
    if !is_valid_name(&req.name) || req.name == BOSS {
        return Err("bad name".into());
    }
    let (name, host) = (&req.name, hostname());
    if has_session(name) {
        let why = format!("a tmux session \"{name}\" exists on {host} already; pick another name");
        return Err(why);
    }
    if let Some(st) = read_status(paths, name) {
        if !matches!(st.state, State::Stopped | State::Dead) && is_running(st.pid, st.started) {
            return Err(format!("a worker {name} runs on {host} already"));
        }
        return Err(format!(
            "a worker named \"{name}\" already exists on {host}; pick another name (or resume it)"
        ));
    }
    if paths.run_script(name).exists() {
        return Err(format!(
            "a worker named \"{name}\" already exists on {host}; pick another name (or resume it)"
        ));
    }
    write_synced_files(paths, &req.files);
    write_text(&paths.brief(&req.name), &req.brief).map_err(|e| format!("write brief: {e}"))?;
    let s = load_settings(paths);
    let identity = if s.force_host_identity { Some(Identity::host()) } else { req.identity };
    let start_dir = if identity.as_ref().is_some_and(Identity::is_none) && s.job_broker {
        let ws = crate::workspace::Workspace::authorize(paths, &crate::paths::user_home(), name, &req.paths)?;
        ws.task.to_string_lossy().into_owned()
    } else {
        if !req.paths.is_empty() && !s.force_host_identity {
            return Err("workspace path grants require a broker-backed none worker on this node".into());
        }
        "~".to_string()
    };
    let brief_path = paths.brief(&req.name).to_string_lossy().into_owned();
    let r = launch(
        paths,
        &LaunchOptions {
            name: req.name.clone(),
            role: Role::Worker,
            choice: req.choice,
            start_dir,
            prompt: Some(format!("[boss] Read your brief in {brief_path} and start.")),
            session_file: None,
            identity,
            routine: req.routine,
        },
    );
    if r.ok {
        Ok(serde_json::json!({ "ok": true, "session": req.name, "brief": brief_path }))
    } else {
        Ok(serde_json::to_value(r).expect("a LaunchResult serializes"))
    }
}

fn session_ok(s: &str) -> bool {
    !s.is_empty() && !s.starts_with("__") && !s.bytes().any(|b| b < 0x20 || b == b':')
}

/// Dispatch `perch remote <op> [args...]`; returns `(exit_code, json_response)`.
pub fn run_remote_op(
    paths: &Paths,
    op: &str,
    args: &[String],
    stdin_json: &str,
    hw: Option<Hw>,
) -> (i32, serde_json::Value) {
    fn payload<T: serde::de::DeserializeOwned>(stdin: &str, what: &str) -> Result<T, String> {
        let v = match stdin.trim() {
            "" => serde_json::json!({}),
            t => serde_json::from_str(t).map_err(|e| format!("invalid json: {e}"))?,
        };
        serde_json::from_value(v).map_err(|e| format!("bad {what} payload: {e}"))
    }
    let arg = args.first().map(String::as_str).unwrap_or("");
    let res = match op {
        "hello" => Ok(serde_json::to_value(remote_hello(paths)).expect("Hello serializes")),
        "sync" => payload(stdin_json, "sync").map(|req| remote_sync(paths, req, hw)),
        "launch" => payload(stdin_json, "launch").and_then(|req| remote_launch(paths, req)),
        // The target is a tmux session name: no `__` viewer sessions, control chars or `:`. resume
        // also uses it as a path component, so it must be an agent name as well.
        "resume" | "kill" | "history" if !session_ok(arg) || (op == "resume" && !is_valid_name(arg)) => {
            return (1, serde_json::json!({ "ok": false, "error": "bad session" }));
        }
        "resume" => Ok(serde_json::to_value(resume(paths, arg)).expect("LaunchResult serializes")),
        "kill" => {
            let r = kill_session(arg);
            Ok(if r.ok {
                serde_json::json!({ "ok": true })
            } else {
                serde_json::json!({ "ok": false, "error": r.err })
            })
        }
        "history" => {
            let r = capture_pane(&format!("={arg}:"), Some(-3000), true);
            Ok(if r.ok {
                serde_json::json!({ "ok": true, "text": r.out.trim_end() })
            } else {
                serde_json::json!({ "ok": false, "error": "no such session" })
            })
        }
        _ => return (2, serde_json::json!({ "ok": false, "error": format!("unknown op {op}") })),
    };
    match res {
        Ok(v) => (0, v),
        Err(e) => (1, serde_json::json!({ "ok": false, "error": e })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn remote_resume_kill_history_refuse_bad_names() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        for op in ["resume", "kill", "history"] {
            for bad in ["", "__perch_view_x", "a:b", "w1\n", "a\x1bb"] {
                let (code, val) = run_remote_op(&paths, op, &[bad.to_string()], "", None);
                assert_eq!((code, val["error"].as_str()), (1, Some("bad session")), "{op} {bad:?}");
            }
            let (code, val) = run_remote_op(&paths, op, &[], "", None);
            assert_eq!((code, val["error"].as_str()), (1, Some("bad session")), "{op} without a name");
        }
        // resume builds paths from the name: a traversal is refused before any file is touched.
        for bad in ["../x", "a/b", "Upper", "."] {
            let (code, val) = run_remote_op(&paths, "resume", &[bad.to_string()], "", None);
            assert_eq!((code, val["error"].as_str()), (1, Some("bad session")), "resume {bad:?}");
        }
        let (code, val) = run_remote_op(&paths, "resume", &["w1".to_string()], "", None);
        assert_eq!(code, 0);
        assert_eq!(val["error"].as_str(), Some("no agent named w1"));
    }

    #[test]
    fn remote_hello_reports_arch_and_version() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let (code, val) = run_remote_op(&paths, "hello", &[], "", None);
        assert_eq!(code, 0);
        assert!(!val["arch"].as_str().unwrap().is_empty());
        assert_eq!(val["version"].as_str().unwrap().len(), 16);
        // The stamp of the app tree; a build in target/ has none (node::app_build_ts).
        assert_eq!(val["buildTs"].as_u64(), Some(crate::node::app_build_ts(None)));
    }

    #[test]
    fn remote_sync_dedups_messages_and_acks_outbox() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        // Outbox message from a worker to boss
        let out_m = send_msg(
            &paths,
            BOSS,
            Msg {
                id: "m_out1".into(),
                ts: 1000,
                from: "w1".into(),
                kind: MsgKind::Done,
                text: "done".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out_m.id, "m_out1");

        // Sync sends inbound message to w1 without acking outbox
        let req1 = SyncRequest {
            msgs: BTreeMap::from([(
                "w1".to_string(),
                vec![Msg {
                    id: "m_in1".into(),
                    ts: 1001,
                    from: BOSS.into(),
                    kind: MsgKind::Message,
                    text: "hi".into(),
                    ..Default::default()
                }],
            )]),
            files: BTreeMap::from([("rules".to_string(), "# Rules\n".to_string())]),
            ack: vec![],
            schedule_ack: vec![],
            schedules: None,
            review_ack: vec![],
        };
        let r1 = remote_sync(&paths, req1, None);
        assert_eq!(r1["outbox"].as_array().unwrap().len(), 1);
        assert_eq!(fs::read_to_string(paths.rules()).unwrap(), "# Rules\n");
        assert_eq!(message_files(&paths.inbox("w1")).len(), 1);

        // Drain inbox so m_in1 is taken, then re-sync with same m_in1 + ack m_out1
        let _ = crate::store::drain_inbox(&paths, "w1");
        let req2 = SyncRequest {
            msgs: BTreeMap::from([(
                "w1".to_string(),
                vec![Msg {
                    id: "m_in1".into(),
                    ts: 1001,
                    from: BOSS.into(),
                    kind: MsgKind::Message,
                    text: "hi".into(),
                    ..Default::default()
                }],
            )]),
            files: BTreeMap::new(),
            ack: vec!["m_out1".into()],
            schedule_ack: vec![],
            schedules: None,
            review_ack: vec![],
        };
        let r2 = remote_sync(&paths, req2, None);
        assert_eq!(r2["outbox"].as_array().unwrap().len(), 0);
        assert_eq!(r2["taken"].as_array().unwrap(), &[serde_json::json!("m_in1")]);
    }
}

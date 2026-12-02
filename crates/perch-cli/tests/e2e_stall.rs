//! End-to-end tests for the Perch stall watchdog (local `perch web` + remote node sync + bridge
//! delivery to boss and worker).
mod common;

use common::{TestEnv, http_get, inbox};
use perch_bridge::protocol::{BridgeCommand, HostMessage};
use perch_bridge::BridgeEngine;
use perch_core::fs_util::{is_running, now_ms, write_json};
use perch_core::paths::Paths;
use perch_core::remote::{SyncRequest, remote_sync};
use perch_core::store::send_msg;
use perch_types::{ActiveTool, BOSS, Msg, MsgKind, Role, State, Status};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Find an alive user-owned ancestor PID that started before `t0` so `is_running(pid, t0)` holds
/// without waiting 60 s in wall-clock time.
fn old_alive_pid(t0: u64) -> Option<u32> {
    let mut pid = std::process::id();
    for _ in 0..32 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = stat.rfind(')')?;
        let ppid: u32 = stat.get(close + 2..)?.split(' ').nth(1)?.parse().ok()?;
        if ppid <= 1 || ppid == pid {
            break;
        }
        if is_running(ppid, t0) {
            return Some(ppid);
        }
        pid = ppid;
    }
    None
}

fn seed_working_worker(
    paths: &Paths,
    name: &str,
    pid: u32,
    started: u64,
    session_file: &Path,
    cmd: &str,
    age: Duration,
) {
    fs::create_dir_all(session_file.parent().unwrap()).unwrap();
    let line = json!({
        "type": "message",
        "id": "m1",
        "message": {
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "tc1",
                "name": "bash",
                "arguments": { "command": cmd }
            }]
        }
    });
    fs::write(session_file, format!("{line}\n")).unwrap();
    let backdated = SystemTime::now() - age;
    fs::File::options()
        .write(true)
        .open(session_file)
        .unwrap()
        .set_modified(backdated)
        .unwrap();

    let st = Status {
        name: name.into(),
        role: Role::Worker,
        state: State::Working,
        headline: "running command".into(),
        milestones: vec!["run".into()],
        completed: 0,
        started,
        updated: started,
        heartbeat: now_ms(),
        pid,
        tmux: Some(name.into()),
        model: Some("fake/m".into()),
        thinking: None,
        cost: 0.0,
        tokens: 0,
        context: None,
        ctx_tokens: None,
        ctx_window: None,
        ctx_limit: None,
        compacted: None,
        activity: vec![0; 12],
        activity_at: started,
        pending: vec![],
        session_file: Some(session_file.to_string_lossy().into_owned()),
        error: None,
        signal: None,
        tool: Some(ActiveTool {
            name: "bash".into(),
            since: started,
            detail: Some("ssh host".into()),
        }),
        caps: Some(vec!["notify".into()]),
        where_dir: None,
        node: None,
        identity: None,
        offline: None,
        routine: None,
        archived: None,
        mail: None,
        background: None,
        subagent_cost: None,
    };
    write_json(&paths.status(name), &st).unwrap();
}

fn seed_running_job(job_state: &Path, job_units: &Path, agent: &str, name: &str) {
    let jdir = job_state.join(name);
    fs::create_dir_all(&jdir).unwrap();
    let unit = format!("agent-job-{name}.service");
    fs::write(
        jdir.join("meta"),
        format!("name={name}\nagent={agent}\nstate=running\nunit={unit}\nnotify=1\nstarted=100\n"),
    )
    .unwrap();
    fs::create_dir_all(job_units).unwrap();
    std::os::unix::fs::symlink("inv-1", job_units.join(format!("invocation:{unit}"))).unwrap();
}

#[test]
fn web_stall_watchdog_alerts_once_and_skips_job_workers() {
    let env = TestEnv::new("e2e-stall-web");
    let paths = env.paths();
    let job_state = env.root.join("jobs");
    let job_units = env.root.join("units");
    let subagent_runs = env.root.join("subagents");
    for d in [&job_state, &job_units, &subagent_runs] {
        fs::create_dir_all(d).unwrap();
    }

    env.fake_settings(json!({ "stallAlertMinutes": 1 }));

    let age = Duration::from_secs(90);
    let t0 = now_ms().saturating_sub(age.as_millis() as u64);
    let pid = old_alive_pid(t0).expect("ancestor pid older than 90 s");
    let long_cmd = format!("ssh macos python3 - <<PY\n{}\nPY", "a".repeat(180));

    seed_working_worker(
        &paths,
        "stuck",
        pid,
        t0,
        &paths.session_dir("stuck").join("s.jsonl"),
        &long_cmd,
        age,
    );
    seed_working_worker(
        &paths,
        "runner",
        pid,
        t0,
        &paths.session_dir("runner").join("s.jsonl"),
        "job wait train",
        age,
    );
    seed_running_job(&job_state, &job_units, "runner", "train");

    let js = job_state.to_string_lossy().into_owned();
    let ju = job_units.to_string_lossy().into_owned();
    let sr = subagent_runs.to_string_lossy().into_owned();
    let web = env.web_with(&[
        ("PERCH_JOB_STATE", &js),
        ("PERCH_JOB_UNITS", &ju),
        ("PERCH_SUBAGENT_RUNS", &sr),
    ]);
    let port = web
        .port()
        .unwrap_or_else(|| panic!("perch web up:\n{}", web.log()));

    // First 5 s check_dead tick fires the stall alert for `stuck`.
    env.until("boss stall alert", 15, || {
        inbox(&paths, BOSS)
            .into_iter()
            .find(|m| m["from"] == "stuck" && m["kind"] == "notify")
    });

    // Wait through a second 5 s tick to verify no duplicate alert is sent.
    std::thread::sleep(Duration::from_secs(7));

    let boss_msgs = inbox(&paths, BOSS);
    assert_eq!(boss_msgs.len(), 1, "expected exactly 1 boss message: {boss_msgs:?}");
    assert_eq!(boss_msgs[0]["from"], "stuck");
    assert_eq!(boss_msgs[0]["kind"], "notify");
    let boss_text = boss_msgs[0]["text"].as_str().unwrap();
    assert!(
        boss_text.starts_with("stuck stalled: no session activity for 1 min; running tool: bash ssh macos python3 - <<PY "),
        "unexpected boss text: {boss_text}"
    );
    let args_part = boss_text.split("running tool: bash ").nth(1).unwrap();
    assert_eq!(args_part.chars().count(), 120, "args must be truncated to 120 chars");

    let stuck_msgs = inbox(&paths, "stuck");
    assert_eq!(stuck_msgs.len(), 1, "expected exactly 1 worker steer note: {stuck_msgs:?}");
    assert_eq!(stuck_msgs[0]["kind"], "notify");
    assert_eq!(stuck_msgs[0]["urgent"], true);
    assert_eq!(
        stuck_msgs[0]["text"],
        "your tool call has been running 1 min without output; abort and rerun with a timeout or in the background"
    );

    assert!(
        inbox(&paths, "runner").is_empty(),
        "worker with running job must not get stall alert"
    );

    let st = http_get(port, "/api/state").expect("/api/state");
    assert!(st["workers"].is_array());
    let chat_text = fs::read_to_string(paths.chat()).unwrap_or_default();
    assert!(
        chat_text.contains("stuck stalled: no session activity for 1 min"),
        "expected activity entry in chat.jsonl: {chat_text}"
    );
    // Avoid waiting 5 s in TestEnv::drop for the borrowed ancestor pid.
    drop(web);
    let _ = fs::remove_file(paths.status("stuck"));
    let _ = fs::remove_file(paths.status("runner"));
}

#[test]
fn node_stall_sync_and_bridge_delivery() {
    let env = TestEnv::new("e2e-stall-node");
    let node_paths = Paths::new(env.root.join("node-home"));
    let host_paths = env.paths();

    write_json(&node_paths.settings(), &json!({ "stallAlertMinutes": 1 })).unwrap();
    let age = Duration::from_secs(95);
    let t0 = now_ms().saturating_sub(age.as_millis() as u64);
    let pid = old_alive_pid(t0).expect("ancestor pid older than 95 s");
    seed_working_worker(
        &node_paths,
        "collector-loc",
        pid,
        t0,
        &node_paths.session_dir("collector-loc").join("s.jsonl"),
        "ssh host python3 - <<PY\nprint('hang')\nPY",
        age,
    );

    // First remote_sync detects the stall and queues boss outbox + urgent worker inbox.
    let res1 = remote_sync(&node_paths, SyncRequest::default(), None);
    let outbox = res1["outbox"].as_array().expect("outbox array");
    assert_eq!(outbox.len(), 1, "expected 1 outbox alert: {outbox:?}");
    let raw_msg = outbox[0].clone();
    let msg_id = raw_msg["id"].as_str().unwrap().to_string();
    assert_eq!(raw_msg["from"], "collector-loc");
    assert_eq!(raw_msg["kind"], "notify");

    // Second remote_sync with ack must NOT emit a duplicate alert.
    let res2 = remote_sync(
        &node_paths,
        SyncRequest {
            ack: vec![msg_id],
            ..Default::default()
        },
        None,
    );
    assert_eq!(res2["outbox"].as_array().unwrap().len(), 0);

    // Forward the node's outbox message into host boss inbox and verify BridgeEngine formatting.
    let boss_msg: Msg = serde_json::from_value(raw_msg).unwrap();
    assert_eq!(boss_msg.kind, MsgKind::Notify);
    send_msg(&host_paths, BOSS, boss_msg).unwrap();

    let now = now_ms();
    let mut boss_engine = BridgeEngine::new(host_paths.clone());
    boss_engine.handle_host(
        HostMessage::Init {
            pid: std::process::id(),
            ppid: 1,
            uptime_ms: 0,
            env_role: Some("boss".into()),
            env_name: Some(BOSS.into()),
            env_dormant: None,
            recalled_role: None,
            tmux_session: Some(BOSS.into()),
            columns: Some(120),
        },
        now,
    );
    boss_engine.handle_host(
        HostMessage::SessionStart {
            cwd: env.root.to_string_lossy().into_owned(),
            session_file: None,
            session_name: None,
            model: Some("fake/m".into()),
            thinking: None,
            has_ui: false,
            mode: Some("rpc".into()),
            context_usage: None,
            entries: vec![],
            branch: vec![],
            available_models: vec![],
            columns: Some(120),
        },
        now + 10,
    );
    let boss_cmds = boss_engine.on_inbox_event(now + 20);
    let delivered_boss = boss_cmds.iter().find_map(|c| match c {
        BridgeCommand::Deliver { text, .. } => Some(text.as_str()),
        _ => None,
    });
    assert!(
        delivered_boss.is_some_and(|t| t.starts_with(
            "[perch] collector-loc stalled: no session activity for 1 min; running tool: bash ssh host python3 - <<PY print('hang') PY"
        )),
        "boss delivery mismatch: {boss_cmds:?}"
    );

    // Verify worker BridgeEngine delivers the stall steer urgently while Working.
    let mut worker_engine = BridgeEngine::new(node_paths.clone());
    worker_engine.handle_host(
        HostMessage::Init {
            pid: std::process::id(),
            ppid: 1,
            uptime_ms: 0,
            env_role: Some("worker".into()),
            env_name: Some("collector-loc".into()),
            env_dormant: None,
            recalled_role: None,
            tmux_session: Some("collector-loc".into()),
            columns: Some(120),
        },
        now,
    );
    worker_engine.handle_host(
        HostMessage::SessionStart {
            cwd: env.root.to_string_lossy().into_owned(),
            session_file: Some(
                node_paths
                    .session_dir("collector-loc")
                    .join("s.jsonl")
                    .to_string_lossy()
                    .into_owned(),
            ),
            session_name: None,
            model: Some("fake/m".into()),
            thinking: None,
            has_ui: false,
            mode: Some("rpc".into()),
            context_usage: None,
            entries: vec![],
            branch: vec![],
            available_models: vec![],
            columns: Some(120),
        },
        now + 10,
    );
    worker_engine.handle_host(
        HostMessage::AgentStart {
            cwd: None,
            is_idle: false,
            has_pending: false,
        },
        now + 15,
    );
    let worker_cmds = worker_engine.on_inbox_event(now + 20);
    let delivered_worker = worker_cmds.iter().find_map(|c| match c {
        BridgeCommand::Deliver { text, urgent, .. } => Some((text.as_str(), *urgent)),
        _ => None,
    });
    assert_eq!(
        delivered_worker,
        Some((
            "[perch] your tool call has been running 1 min without output; abort and rerun with a timeout or in the background",
            true
        )),
        "worker delivery mismatch: {worker_cmds:?}"
    );
}

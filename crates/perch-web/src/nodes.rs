//! The node sync loop (`web/nodes.ts`): keeps the mirrors of agents on other devices current, so
//! the boss's tools and the dashboard keep reading local files.
//!
//! Every 2 s for a node with live agents (every 30 s otherwise, and at once after a kick), one ssh
//! call to `perch remote sync` there; then one rsync --append pulls session files, events.jsonl and
//! inbox.log. The node's state goes to nodes/<node>.json. The boss gets one notice when a node with
//! workers goes away and one when it is back, and one when its host key no longer matches.

use crate::app::App;
use perch_core::fs_util::{mtime_ms, now_ms, read_json, read_text, write_json};
use perch_core::node::{
    Ran, UpgradeCheck, allow_node_downgrade, app_build_ts, app_version, check_node_upgrade,
    classify_ssh_error, load_nodes, node_home, perch_cmd, push_app_sync, remote_cmd, rsync_via,
    ssh_sync, state_text, synced_files,
};
use perch_core::paths::Paths;
use crate::router::chat;
use perch_core::store::{message_files, read_status, send_msg};
use perch_types::{AgentNodeRef, Msg, MsgKind, Node, NodeAgentLiveness, NodeLive, NodeState, State, BOSS};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FAST: u64 = 2000;
const SLOW: u64 = 30_000;
const AWAY_AFTER: u32 = 3; // failed cycles in a row before the boss is told a node is gone

#[derive(Default)]
struct Mem {
    busy: bool,
    last: u64,
    fails: u32,
    told: Option<NodeState>,
    sent: HashMap<String, String>,
    ack: Vec<String>,
    schedule_ack: Vec<String>,
    review_ack: Vec<String>,
    got: Vec<String>,
    home: Option<String>,
    dirs: HashSet<String>,
    /// Stopped/dead agents pulled once after they stopped, with their status's `updated` then:
    /// their folders no longer change, so the 2 s pull skips them until their status does.
    settled: HashMap<String, u64>,
    downgrade_warned: Option<(u64, u64)>,
}

/// One agent in a node's answer: name, stopped or dead, its status's `updated`.
type Present<'a> = (&'a String, bool, u64);

/// Agents whose session, events and inbox log to pull: every running one, and a stopped or dead
/// one once more after each status change (its last lines) until that pull succeeded.
fn to_pull<'a>(present: &[Present<'a>], settled: &HashMap<String, u64>) -> Vec<&'a String> {
    present.iter().filter(|(a, gone, at)| !gone || settled.get(*a) != Some(at)).map(|(a, _, _)| *a).collect()
}

/// Run a command with a timeout (killed after it). `code: None` when it could not run or timed out.
pub fn run_cmd(prog: &str, args: &[String], input: Option<&str>, timeout: Duration) -> Ran {
    let mut c = Command::new(prog);
    c.args(args).stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Ran { code: None, out: String::new(), err: e.to_string() },
    };
    if let Some(data) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        let data = data.to_string();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(data.as_bytes());
        });
    }
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t1 = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = so.read_to_end(&mut s);
        s
    });
    let t2 = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = se.read_to_end(&mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let out = String::from_utf8_lossy(&t1.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&t2.join().unwrap_or_default()).into_owned();
    Ran { code: status.and_then(|s| s.code()), out, err }
}

/// Mirrored agents of a node (agents/<name>/node.json), with or without a status yet.
pub fn agents_on(paths: &Paths, node: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(paths.agents()) else { return vec![] };
    let mut out: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|d| read_json::<AgentNodeRef>(&paths.agent_node(d)).is_some_and(|r| r.node == node))
        .collect();
    out.sort();
    out
}

fn inbox_files(paths: &Paths, name: &str) -> Vec<String> {
    let mut v = message_files(&paths.inbox(name));
    v.sort();
    v
}

/// Write a file only when its content changes (keeps mtimes, and the dashboard's fingerprint, quiet).
fn put(file: &std::path::Path, data: &Value) {
    let mut text = serde_json::to_string_pretty(data).unwrap_or_default();
    text.push('\n');
    if read_text(file).as_deref() != Some(text.as_str()) {
        let _ = write_json(file, data);
    }
}

pub fn notice(paths: &Paths, text: String) {
    let _ = send_msg(paths, BOSS, Msg::new("perch", MsgKind::Notice, text));
}

fn set_live(app: &App, n: &Node, state: NodeState, why: Option<String>, on: Option<&Value>) -> bool {
    let paths = &app.paths;
    let prev: Option<NodeLive> = read_json(&paths.node_live(&n.name));
    let now = now_ms();
    let since = match &prev {
        Some(p) if p.state == state => p.since,
        _ => now,
    };
    let hw = on.and_then(|r| r.get("hw")).filter(|h| !h.is_null()).and_then(|h| serde_json::from_value(h.clone()).ok());
    let next = if state == NodeState::On {
        let r = on.unwrap();
        NodeLive {
            state,
            at: now,
            since,
            why: None,
            home: r.get("home").and_then(Value::as_str).map(str::to_string),
            host: r.get("host").and_then(Value::as_str).map(str::to_string),
            agents: serde_json::from_value(r.get("__agents").cloned().unwrap_or(Value::Null)).ok(),
            sessions: Some(r.get("sessions").and_then(|s| serde_json::from_value(s.clone()).ok()).unwrap_or_default()),
            hw: hw.clone().or_else(|| prev.as_ref().and_then(|p| p.hw.clone())),
        }
    } else {
        // Off or unreachable: only the last hardware sample stays (shown greyed, with its age).
        NodeLive { state, at: now, since, why, home: None, host: None, agents: None, sessions: None, hw: prev.as_ref().and_then(|p| p.hw.clone()) }
    };
    let _ = write_json(&paths.node_live(&n.name), &next);
    app.archive.archive(&n.name, state, hw, now);
    prev.as_ref().map(|p| p.state) != Some(next.state)
        || prev.as_ref().and_then(|p| p.agents.clone()) != next.agents
        || prev.as_ref().and_then(|p| p.sessions.clone()) != next.sessions
}

/// Tell the boss when a node with workers goes away or comes back, or its host key changed.
fn notices(paths: &Paths, n: &Node, state: NodeState, why: Option<&str>, x: &mut Mem) {
    let live: Vec<String> = agents_on(paths, &n.name)
        .into_iter()
        .filter(|a| read_status(paths, a).is_none_or(|s| s.state != State::Stopped && s.state != State::Dead))
        .collect();
    if state == NodeState::On {
        x.fails = 0;
        if x.told.is_some_and(|t| t != NodeState::On) {
            let tail = if live.is_empty() { String::new() } else { format!(": {} resynced; waiting messages are delivered now", live.join(", ")) };
            notice(paths, format!("Node {} is back{tail}.", n.name));
            chat(paths, "act", format!("node {} is back", n.name), None);
        }
        x.told = Some(NodeState::On);
        return;
    }
    x.fails += 1;
    let urgent = matches!(state, NodeState::HostKeyChanged | NodeState::NotAllowed);
    if x.told == Some(state) || (!urgent && (x.fails < AWAY_AFTER || live.is_empty())) {
        return;
    }
    if !urgent && x.told.is_some_and(|t| t != NodeState::On) {
        return; // already told it is away (off <-> unreachable)
    }
    x.told = Some(state);
    let who = if live.is_empty() {
        String::new()
    } else {
        format!(" Its workers {} show offline; messages to them wait here and land when it is back.", live.join(", "))
    };
    let what = state_text(&n.name, state);
    let mut cap = what.clone();
    if let Some(f) = cap.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    notice(paths, format!("{cap}: {}.{who}{}", why.unwrap_or(""), if urgent { " perch refuses to connect until this is fixed." } else { "" }));
    chat(paths, "act", what, None);
}

/// Message ids also name files here (picked/, inbox/).
pub fn msg_id_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// What a node's workers may say to the boss: their own reports, under their own names.
pub fn from_node(m: &Value, agents: &[String]) -> Option<Msg> {
    let id = m.get("id").map(js_string).filter(|s| msg_id_ok(s))?;
    let text = m.get("text")?.as_str()?;
    let kind = match m.get("kind")?.as_str()? {
        "question" => MsgKind::Question,
        "settled" => MsgKind::Settled,
        "done" => MsgKind::Done,
        "error" => MsgKind::Error,
        "notify" => MsgKind::Notify,
        _ => return None,
    };
    let from = m.get("from").and_then(Value::as_str);
    let ok_from = from.is_some_and(|f| agents.iter().any(|a| a == f))
        || (kind == MsgKind::Notify && from.is_some_and(|f| f.encode_utf16().count() <= 40 && f != BOSS));
    if !ok_from {
        return None;
    }
    let ref_id = match m.get("ref") {
        None => None,
        Some(r) => {
            let s = js_string(r);
            if !msg_id_ok(&s) {
                return None;
            }
            (!matches!(r, Value::Null | Value::Bool(false)) && r.as_str() != Some("")).then_some(s)
        }
    };
    let mut meta = serde_json::Map::new();
    if let Some(d) = m.get("meta").and_then(|x| x.get("dead")).and_then(Value::as_str) {
        meta.insert("dead".into(), Value::String(d.chars().take(300).collect()));
    }
    for k in ["noProgress", "heldMin"] {
        if let Some(v) = m.get("meta").and_then(|x| x.get(k)).filter(|v| v.is_number()) {
            meta.insert(k.into(), v.clone());
        }
    }
    let ts = m.get("ts").and_then(Value::as_f64).filter(|t| *t != 0.0 && t.is_finite()).map_or_else(now_ms, |t| t as u64);
    Some(Msg {
        id,
        ts,
        from: from.unwrap().to_string(),
        kind,
        text: text.chars().take(100_000).collect(),
        ref_id,
        urgent: (m.get("urgent") == Some(&Value::Bool(true))).then_some(true),
        meta: (!meta.is_empty()).then_some(meta),
        ..Default::default()
    })
}

fn cycle(app: &App, n: &Node, x: &Mutex<Mem>) -> bool {
    let paths = &app.paths;
    let agents = agents_on(paths, &n.name);
    let home = x.lock().unwrap().home.clone();
    let mut msgs: BTreeMap<String, Vec<(Msg, Vec<&'static str>)>> = BTreeMap::new();
    let media_dir = paths.media_dir().to_string_lossy().into_owned();
    let files_dir = paths.files_dir().to_string_lossy().into_owned();
    let mut copy: BTreeMap<&'static str, std::collections::BTreeSet<String>> = BTreeMap::new();
    for a in &agents {
        for f in inbox_files(paths, a) {
            let Some(mut msg) = read_json::<Msg>(&paths.inbox(a).join(&f)) else { continue };
            if msg.id.is_empty() {
                continue;
            }
            let kinds: Vec<&'static str> = [("media", msg.images.as_ref()), ("files", msg.files.as_ref())]
                .into_iter()
                .filter(|(_, l)| l.is_some_and(|l| !l.is_empty()))
                .map(|(k, _)| k)
                .collect();
            if !kinds.is_empty() && home.is_none() {
                continue; // its home is not known yet: next cycle
            }
            for k in &kinds {
                let local = if *k == "media" { &media_dir } else { &files_dir };
                let there = format!("{}/{k}", home.as_deref().unwrap_or(""));
                let list = if *k == "media" { msg.images.clone().unwrap() } else { msg.files.clone().unwrap() };
                for i in &list {
                    if i.starts_with(&format!("{local}/")) && std::path::Path::new(i).exists() {
                        copy.entry(k).or_default().insert(i.clone());
                    }
                }
                let moved: Vec<String> = list.iter().map(|i| i.replacen(local.as_str(), &there, 1)).collect();
                if *k == "media" {
                    msg.images = Some(moved);
                } else {
                    msg.files = Some(moved);
                }
                msg.text = msg.text.split(&format!("{local}/")).collect::<Vec<_>>().join(&format!("{there}/"));
            }
            msgs.entry(a.clone()).or_default().push((msg, kinds));
        }
    }
    for (k, set) in &copy {
        let h = home.clone().unwrap_or_default();
        let made = x.lock().unwrap().dirs.contains(*k);
        if !made && ssh_sync(paths, n, &remote_cmd(n, &["install", "-d", "-m", "700", &format!("{h}/{k}")]), None).code == Some(0) {
            x.lock().unwrap().dirs.insert(k.to_string());
        }
        let mut args: Vec<String> = vec!["-t".into(), "--no-links".into(), "--chmod=Fu=rw,Fgo=".into()];
        args.extend(rsync_via(paths, n));
        args.extend(set.iter().cloned());
        args.push(format!("{}:{h}/{k}/", n.target));
        let r = run_cmd("rsync", &args, None, Duration::from_millis(if *k == "files" { 900_000 } else { 60_000 }));
        if r.code != Some(0) {
            for list in msgs.values_mut() {
                list.retain(|(_, kinds)| !kinds.contains(k));
            }
            msgs.retain(|_, l| !l.is_empty());
        }
    }
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    {
        let mem = x.lock().unwrap();
        for (k, t) in synced_files(paths) {
            if !t.is_empty() && mem.sent.get(&k) != Some(&t) {
                files.insert(k, t);
            }
        }
    }
    let (ack, schedule_ack, review_ack) = {
        let mem = x.lock().unwrap();
        (mem.ack.clone(), mem.schedule_ack.clone(), mem.review_ack.clone())
    };
    let node_schedules: Vec<perch_types::ScheduleEntry> = perch_core::schedule::list_entries(paths, false)
        .into_iter()
        .filter(|e| agents.iter().any(|a| a == &e.target))
        .collect();
    let plain: BTreeMap<String, Vec<Msg>> = msgs.into_iter().map(|(a, l)| (a, l.into_iter().map(|(m, _)| m).collect())).collect();
    let input = serde_json::json!({
        "msgs": plain,
        "files": files,
        "ack": ack,
        "scheduleAck": schedule_ack,
        "schedules": node_schedules,
        "reviewAck": review_ack,
    }).to_string();
    let mut ssh_args = perch_core::node::ssh_opts(paths, n);
    ssh_args.extend([n.target.clone(), "--".into(), perch_cmd(n, "sync", &[])]);
    let r = run_cmd("ssh", &ssh_args, Some(&input), Duration::from_secs(30));
    let mut changed = false;
    if r.code == Some(255) || r.code.is_none() {
        let (st, why) = classify_ssh_error(r.code, &r.err);
        x.lock().unwrap().sent.clear(); // push the settings again when it is back
        changed |= set_live(app, n, st, Some(why.clone()), None);
        notices(paths, n, st, Some(&why), &mut x.lock().unwrap());
        return changed;
    }
    let res: Option<Value> = if r.code == Some(0) { serde_json::from_str(&r.out).ok() } else { None };
    let ok = res.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool) == Some(true);
    let arch = res.as_ref().and_then(|v| v.get("arch")).and_then(Value::as_str).filter(|a| !a.is_empty()).map(str::to_string);
    let version = res.as_ref().and_then(|v| v.get("version")).and_then(Value::as_str).map(str::to_string);
    let remote_ts = res.as_ref().and_then(|v| v.get("buildTs")).and_then(Value::as_u64).unwrap_or(0);
    let want = app_version(None, arch.as_deref());
    let local_ts = app_build_ts(None);
    let decision = if !ok {
        UpgradeCheck::Upgrade
    } else {
        check_node_upgrade(&want, local_ts, version.as_deref(), remote_ts, allow_node_downgrade())
    };
    match decision {
        UpgradeCheck::UpToDate => {
            x.lock().unwrap().downgrade_warned = None;
        }
        UpgradeCheck::Downgrade { local_ts, remote_ts } => {
            let mut mem = x.lock().unwrap();
            if mem.downgrade_warned != Some((local_ts, remote_ts)) {
                mem.downgrade_warned = Some((local_ts, remote_ts));
                eprintln!(
                    "node {}: refusing to downgrade .perch/app/perch during sync (node buildTs={remote_ts}, local buildTs={local_ts})",
                    n.name
                );
            }
        }
        UpgradeCheck::Upgrade => {
            // perch is missing or older there: copy it, and sync again on the next cycle. Without an
            // answer (no perch there yet, e.g. the first sync after moving from the TS app) the node is
            // asked its architecture: the host's binary would not run on an aarch64 node.
            let arch = arch.or_else(|| {
                let u = ssh_sync(paths, n, &remote_cmd(n, &["uname", "-m"]), None);
                Some(u.out.trim().to_string()).filter(|a| u.code == Some(0) && !a.is_empty())
            });
            let pushed = push_app_sync(paths, n, arch.as_deref().unwrap_or(&perch_core::node::host_arch()));
            let _ = node_home(n);
            if pushed.code != Some(0) || !ok {
                let src = if pushed.code != Some(0) { pushed.err } else if !r.err.is_empty() { r.err.clone() } else { r.out.clone() };
                let last: String = src.trim().lines().last().unwrap_or("").chars().take(300).collect();
                let why = format!("perch does not run there: {last}");
                if !ok {
                    changed |= set_live(app, n, NodeState::Error, Some(why.clone()), None);
                    notices(paths, n, NodeState::Error, Some(&why), &mut x.lock().unwrap());
                    return changed;
                }
            }
        }
    }
    let res = res.unwrap();
    {
        let mut mem = x.lock().unwrap();
        mem.ack.clear();
        mem.schedule_ack.clear();
        mem.review_ack.clear();
        for (k, t) in &files {
            mem.sent.insert(k.clone(), t.clone());
        }
        mem.home = res.get("home").and_then(Value::as_str).map(str::to_string);
    }
    // The agents' state, written here.
    let reports = res.get("agents").cloned().unwrap_or(Value::Null);
    let mut live_agents: BTreeMap<String, NodeAgentLiveness> = BTreeMap::new();
    for a in &agents {
        let Some(rep) = reports.get(a).filter(|r| !r.is_null()) else { continue };
        let _ = std::fs::create_dir_all(paths.agent(a));
        if let Some(st) = rep.get("status") {
            put(&paths.status(a), st);
        }
        if let Some(e) = rep.get("exit").filter(|e| !e.is_null()) {
            put(&paths.exit_info(a), e);
        }
        let _ = std::fs::create_dir_all(paths.picked(a));
        let mut want = HashSet::new();
        for pk in rep.get("picked").and_then(Value::as_array).cloned().unwrap_or_default() {
            let id = pk.get("id").map(js_string).unwrap_or_default();
            if !msg_id_ok(&id) {
                continue; // a file name here: never a path
            }
            want.insert(format!("{id}.json"));
            put(&paths.picked(a).join(format!("{id}.json")), &pk);
        }
        if let Ok(rd) = std::fs::read_dir(paths.picked(a)) {
            for f in rd.flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                if name.ends_with(".json") && !want.contains(&name) {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
        let truthy = |v: Option<&Value>| matches!(v, Some(Value::Bool(true))) || v.and_then(Value::as_f64).is_some_and(|n| n != 0.0);
        live_agents.insert(a.clone(), NodeAgentLiveness { running: truthy(rep.get("running")), tmux: truthy(rep.get("tmux")) });
    }
    // Messages the node has taken leave the inbox here.
    let taken: Vec<String> = res.get("taken").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    for a in &agents {
        for f in inbox_files(paths, a) {
            if taken.iter().any(|id| f.ends_with(&format!("-{id}.json"))) {
                let _ = std::fs::remove_file(paths.inbox(a).join(&f));
            }
        }
    }
    // What its agents sent to the boss.
    for raw in res.get("outbox").and_then(Value::as_array).cloned().unwrap_or_default() {
        let msg = from_node(&raw, &agents);
        let mut mem = x.lock().unwrap();
        match msg {
            Some(msg) if !mem.got.contains(&msg.id) => {
                if let Some(d) = msg.meta.as_ref().and_then(|m| m.get("dead")).and_then(Value::as_str) {
                    chat(paths, "act", format!("{} died on {}: {d}", msg.from, n.name), Some(msg.from.clone()));
                } else if msg.kind == MsgKind::Notify && msg.text.contains(" stalled: ") {
                    chat(paths, "act", format!("{} (on {})", msg.text, n.name), Some(msg.from.clone()));
                }
                mem.got.push(msg.id.clone());
                let _ = send_msg(paths, BOSS, msg);
            }
            Some(_) => {}
            None => eprintln!(
                "node {}: dropped a message that is not a worker report ({} from {})",
                n.name,
                raw.get("kind").map(js_string).unwrap_or("undefined".into()).chars().take(20).collect::<String>(),
                raw.get("from").map(js_string).unwrap_or("undefined".into()).chars().take(40).collect::<String>()
            ),
        }
        if let Some(id) = raw.get("id").and_then(Value::as_str) {
            mem.ack.push(id.chars().take(64).collect());
        }
    }
    {
        let mut mem = x.lock().unwrap();
        let l = mem.got.len();
        if l > 500 {
            mem.got.drain(..l - 500);
        }
    }
    // Worker-scoped schedule ops relayed from this node (validated against this node's agents).
    for raw_op in res.get("scheduleOps").and_then(Value::as_array).cloned().unwrap_or_default() {
        match serde_json::from_value::<perch_types::ScheduleOp>(raw_op.clone()) {
            Ok(op) => {
                let op_id = op.op_id().to_string();
                if let Err(e) = perch_core::schedule::apply_node_op(paths, op, &agents, now_ms()) {
                    eprintln!("node {}: {e}", n.name);
                }
                x.lock().unwrap().schedule_ack.push(op_id);
            }
            Err(e) => {
                eprintln!("node {}: ignored malformed schedule op: {e}", n.name);
                if let Some(id) = raw_op.get("opId").and_then(Value::as_str) {
                    x.lock().unwrap().schedule_ack.push(id.chars().take(64).collect());
                }
            }
        }
    }
    // Session files and logs: they only grow, so rsync appends the new tail.
    let rhome = res.get("home").and_then(Value::as_str).unwrap_or("").to_string();
    // Staged media reviews submitted by sandboxed workers on this node: rsync into a private
    // staging dir, re-validate & ingest into the orchestrator's review queue, then ack for cleanup.
    for raw_rev in res.get("reviews").and_then(Value::as_array).cloned().unwrap_or_default() {
        let slot = raw_rev.get("slot").and_then(Value::as_u64).map(|s| s as usize);
        let id = raw_rev.get("id").and_then(Value::as_str).unwrap_or("");
        let Some(slot) = slot.filter(|&s| s < perch_types::REVIEW_SLOTS) else { continue };
        if !perch_core::store::is_valid_review_id(id) || rhome.is_empty() {
            continue;
        }
        if perch_core::reviews::review_entry(paths, id).is_some() {
            x.lock().unwrap().review_ack.push(id.to_string());
            continue;
        }
        let reviews_root = paths.reviews();
        if std::fs::create_dir_all(&reviews_root).is_err() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&reviews_root, std::fs::Permissions::from_mode(0o700));
        }
        let stage = reviews_root.join(format!(".node-{id}"));
        let _ = std::fs::remove_dir_all(&stage);
        if std::fs::create_dir(&stage).is_err() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o700));
        }
        let mut rargs: Vec<String> = ["-rt", "--no-links", "--chmod=Du=rwx,Dgo=,Fu=rw,Fgo="].map(String::from).to_vec();
        rargs.extend(rsync_via(paths, n));
        rargs.push(format!("{}:{rhome}/reviews/{slot}/", n.target));
        rargs.push(format!("{}/", stage.display()));
        let ran = run_cmd("rsync", &rargs, None, Duration::from_secs(300));
        if ran.code == Some(0) {
            match perch_core::reviews::ingest_staged_node_review(paths, &stage, &agents) {
                Ok(_) => {
                    x.lock().unwrap().review_ack.push(id.to_string());
                }
                Err(e) if e.contains("Review queue is full") => {
                    eprintln!("node {}: review {id} deferred (orchestrator queue full)", n.name);
                }
                Err(e) => {
                    eprintln!("node {}: rejected review {id}: {e}", n.name);
                    x.lock().unwrap().review_ack.push(id.to_string());
                }
            }
        } else {
            eprintln!("node {}: rsync review {id} failed: {}", n.name, ran.err.trim().lines().last().unwrap_or(""));
        }
        let _ = std::fs::remove_dir_all(&stage);
    }
    let present: Vec<Present> = agents
        .iter()
        .filter_map(|a| {
            let st = reports.get(a.as_str()).filter(|r| !r.is_null())?.get("status");
            let state = st.and_then(|s| s.get("state")).and_then(Value::as_str);
            let at = st.and_then(|s| s.get("updated")).and_then(Value::as_u64).unwrap_or(0);
            Some((a, matches!(state, Some("stopped" | "dead")), at))
        })
        .collect();
    let pull = {
        let mut mem = x.lock().unwrap();
        mem.settled.retain(|a, _| present.iter().any(|(p, gone, _)| *p == a && *gone));
        to_pull(&present, &mem.settled)
    };
    if !pull.is_empty() {
        let mut args: Vec<String> = ["-rt", "--no-links", "--append", "--relative", "--chmod=Du=rwx,Dgo=,Fu=rw,Fgo="].map(String::from).to_vec();
        args.extend(rsync_via(paths, n));
        for a in &pull {
            for f in ["session", "events.jsonl", "inbox.log"] {
                args.push(format!("{}:{rhome}/agents/./{a}/{f}", n.target));
            }
        }
        args.push(format!("{}/", paths.agents().display()));
        let ran = run_cmd("rsync", &args, None, Duration::from_secs(300));
        if matches!(ran.code, Some(0) | Some(23) | Some(24)) {
            let mut mem = x.lock().unwrap();
            for (a, gone, at) in &present {
                if *gone && pull.contains(a) {
                    mem.settled.insert((*a).clone(), *at);
                }
            }
        } else {
            eprintln!("node {}: rsync: {}", n.name, ran.err.trim().lines().last().unwrap_or(""));
        }
    }
    if let Some(hw) = res.get("hw").filter(|h| !h.is_null()).and_then(|h| serde_json::from_value(h.clone()).ok()) {
        app.devices.record(&n.name, &hw);
    }
    let mut on = res.clone();
    on["__agents"] = serde_json::to_value(&live_agents).unwrap_or(Value::Null);
    set_live(app, n, NodeState::On, None, Some(&on));
    notices(paths, n, NodeState::On, None, &mut x.lock().unwrap());
    true
}

/// Whether a node needs a cycle now.
fn due(paths: &Paths, n: &Node, x: &Mem, now: u64) -> bool {
    if x.busy {
        return false;
    }
    let kicked = mtime_ms(&paths.node_dir().join(format!("{}.kick", n.name)));
    if kicked > x.last {
        return true;
    }
    let active = agents_on(paths, &n.name).iter().any(|a| {
        read_status(paths, a).is_none_or(|s| s.state != State::Stopped && s.state != State::Dead) || !inbox_files(paths, a).is_empty()
    });
    now.saturating_sub(x.last) >= if active { FAST } else { SLOW }
}

/// Start the loop (every 250 ms: which nodes are due).
pub fn start(app: Arc<App>) {
    if let Err(e) = perch_core::node::node_key(&app.paths) {
        eprintln!("perch nodes: no node key: {e}");
    }
    let mems: Arc<Mutex<HashMap<String, Arc<Mutex<Mem>>>>> = Arc::default();
    tokio::spawn(async move {
        let mut stop = app.shutdown.subscribe();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = stop.changed() => return,
            }
            let a = app.clone();
            let mems = mems.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let now = now_ms();
                for n in load_nodes(&a.paths) {
                    let x = mems.lock().unwrap().entry(n.name.clone()).or_default().clone();
                    {
                        let mut m = x.lock().unwrap();
                        if !due(&a.paths, &n, &m, now) {
                            continue;
                        }
                        m.busy = true;
                        m.last = now;
                    }
                    let a2 = a.clone();
                    std::thread::spawn(move || {
                        if cycle(&a2, &n, &x) {
                            a2.push();
                        }
                        x.lock().unwrap().busy = false;
                    });
                }
            })
            .await;
        }
    });
}

/// node.sh with the boss's public node key and address filled in.
pub fn node_script(paths: &Paths, from: &str) -> Result<String, String> {
    let tpl = read_text(&perch_core::node::app_root().join("scripts/node.sh")).ok_or("node.sh template missing")?;
    let key = perch_core::node::node_key(paths)?;
    Ok(fill_node_script(&tpl, &key, from))
}

/// TS replaced the first `__PERCH_NODE_KEY__`/`__PERCH_NODE_FROM__`; the Rust template names both
/// placeholders in its header comment too, so only the quoted values (`KEY='...'`,
/// `${PERCH_NODE_FROM:-'...'}`) are filled: a filled comment left the script without a key.
fn fill_node_script(tpl: &str, key: &str, from: &str) -> String {
    tpl.replacen("'__PERCH_NODE_KEY__'", &format!("'{key}'"), 1)
        .replacen("'__PERCH_NODE_FROM__'", &format!("'{from}'"), 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn from_node_only_takes_worker_reports() {
        let agents = vec!["alpha".to_string()];
        let ok = from_node(&json!({"id":"m1","ts":5,"from":"alpha","kind":"done","text":"hi","meta":{"dead":"x","other":1}}), &agents).unwrap();
        assert_eq!(ok.from, "alpha");
        assert_eq!(ok.meta.unwrap().len(), 1);
        assert!(from_node(&json!({"id":"m1","from":"boss","kind":"done","text":"hi"}), &agents).is_none());
        assert!(from_node(&json!({"id":"m1","from":"alpha","kind":"user","text":"hi"}), &agents).is_none());
        assert!(from_node(&json!({"id":"../x","from":"alpha","kind":"done","text":"hi"}), &agents).is_none());
        assert!(from_node(&json!({"id":"m1","from":"alpha","kind":"done","text":"hi","ref":"a/b"}), &agents).is_none());
        assert!(from_node(&json!({"id":"m1","from":"job-x","kind":"notify","text":"hi"}), &agents).is_some());
        assert!(from_node(&json!({"id":"m1","from":"boss","kind":"notify","text":"hi"}), &agents).is_none());
    }

    // Port of TS `test/node-sync.test.ts`.
    fn report() -> Value {
        json!({ "id": "mabc123def", "ts": 1, "from": "nw", "kind": "done", "text": "finished" })
    }
    fn with(k: &str, v: Value) -> Value {
        let mut r = report();
        r[k] = v;
        r
    }
    fn nw() -> Vec<String> {
        vec!["nw".to_string()]
    }

    #[test]
    fn node_sync_own_report_passes_trimmed_to_known_fields() {
        let mut r = report();
        r["images"] = json!(["/home/x/.pi/agent/auth.json"]);
        r["files"] = json!(["/etc/passwd"]);
        r["meta"] = json!({ "dead": "oom", "other": 1 });
        let m = from_node(&r, &nw()).unwrap();
        assert_eq!(
            serde_json::to_value(&m).unwrap(),
            json!({ "id": "mabc123def", "ts": 1, "from": "nw", "kind": "done", "text": "finished", "meta": { "dead": "oom" } })
        );
    }

    #[test]
    fn node_sync_drops_messages_posing_as_user_perch_or_another_agent() {
        for kind in ["user", "user_answer", "tap"] {
            assert!(from_node(&with("kind", json!(kind)), &nw()).is_none(), "{kind}");
        }
        assert!(from_node(&with("from", json!("gs-worker")), &nw()).is_none());
        let mut boss = with("from", json!("boss"));
        boss["kind"] = json!("notify");
        assert!(from_node(&boss, &nw()).is_none());
        let mut cli = with("from", json!("cli"));
        cli["kind"] = json!("notify");
        assert_eq!(from_node(&cli, &nw()).map(|m| m.kind), Some(MsgKind::Notify));
    }

    #[test]
    fn node_sync_drops_ids_that_would_be_paths() {
        assert!(from_node(&with("id", json!("../../boss/inbox/x")), &nw()).is_none());
        let mut q = with("kind", json!("question"));
        q["ref"] = json!("../q");
        assert!(from_node(&q, &nw()).is_none());
        assert!(!msg_id_ok("../../../.config/x"));
        assert!(msg_id_ok("m1abc2def3"));
    }

    #[test]
    fn node_script_fills_the_values_not_the_comment() {
        let tpl = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/node.sh")).unwrap();
        let s = fill_node_script(&tpl, "ssh-ed25519 AAAAkey perch", "100.64.0.1");
        assert!(s.contains("\nKEY='ssh-ed25519 AAAAkey perch'\n"), "{s}");
        assert!(s.contains("FROM=${PERCH_NODE_FROM:-'100.64.0.1'}\n"), "{s}");
    }

    #[test]
    fn node_pull_skips_settled_stopped_agents_after_one_last_pull() {
        let (run, stop, dead) = ("run".to_string(), "stop".to_string(), "dead".to_string());
        let mut present = [(&run, false, 1), (&stop, true, 5), (&dead, true, 7)];
        let mut settled = HashMap::new();
        assert_eq!(to_pull(&present, &settled), vec![&run, &stop, &dead], "the final pull after a stop");
        settled.extend([(stop.clone(), 5), (dead.clone(), 7)]);
        assert_eq!(to_pull(&present, &settled), vec![&run], "then only running agents");
        settled.insert(run.clone(), 1);
        assert_eq!(to_pull(&present, &settled), vec![&run], "a running agent is always pulled");
        present[2].2 = 9; // dead -> ended: its status changed, so one more pull
        assert_eq!(to_pull(&present, &settled), vec![&run, &dead]);
    }

    #[test]
    fn run_cmd_times_out() {
        let r = run_cmd("sleep", &["5".into()], None, Duration::from_millis(100));
        assert_eq!(r.code, None);
        let r = run_cmd("cat", &[], Some("abc"), Duration::from_secs(5));
        assert_eq!((r.code, r.out.as_str()), (Some(0), "abc"));
    }
}

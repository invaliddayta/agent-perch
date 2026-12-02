//! Automatic detection of stuck workers (no `session.jsonl` growth while working).
//! Shared by `perch-web` (local workers) and `perch remote sync` (node workers).
//!
//! When a worker is in `State::Working`, its `session.jsonl` byte size has not changed for at
//! least `stallAlertMinutes` (default 20; 0 disables), and it is not waiting on its own running
//! `job` or async subagent (`background::all`), Perch alerts both:
//! - the boss: `[perch] <worker> stalled: no session activity for N min; running tool: <name> <first 120 chars of args>`
//! - the worker: an urgent `tell`-style steering note asking it to abort and run with a timeout
//!
//! Alerts fire once per stall and repeat after 60 min if the worker stays stuck. Persisted in
//! `$PERCH_HOME/stall/<name>.json` so both `perch-web` restarts and one-shot `perch remote sync`
//! invocations preserve the stall clock and never double-alert.

use crate::background::{self, Dirs};
use crate::fs_util::{mtime_ms, read_json, write_json};
use crate::paths::Paths;
use crate::store::{load_settings, read_status, send_msg, stall_alert_minutes};
use perch_types::{BOSS, Msg, MsgKind, Role, State, Status};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Repeat interval for an ongoing stall (60 min).
pub const REPEAT_ALERT_MS: u64 = 60 * 60_000;
const TOOL_ARGS_MAX_CHARS: usize = 120;
const SESSION_TAIL_BYTES: u64 = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StallTrack {
    started: u64,
    session_file: String,
    last_size: u64,
    quiet_since: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_alert_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallAlert {
    pub name: String,
    pub minutes: u64,
    pub tool: String,
    pub boss_text: String,
    pub worker_text: String,
}

fn compact_args(raw: &str) -> String {
    let one_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(TOOL_ARGS_MAX_CHARS).collect()
}

fn format_tool_args(args: &Value) -> String {
    if let Some(cmd) = args.get("command").and_then(Value::as_str) {
        return compact_args(cmd);
    }
    match args {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::String(s) => compact_args(s),
        other => compact_args(&other.to_string()),
    }
}

/// Inspect the tail of `session_path` for the most recent assistant `toolCall` that has no
/// matching `toolResult` yet.
fn pending_tool_from_session(session_path: &Path) -> Option<(String, String)> {
    let mut f = fs::File::open(session_path).ok()?;
    let len = f.metadata().ok()?.len();
    let skip = len.saturating_sub(SESSION_TAIL_BYTES);
    if skip > 0 {
        f.seek(SeekFrom::Start(skip)).ok()?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if skip > 0 {
        // First slice may start mid-line.
        let _ = lines.next();
    }
    let mut open: Vec<(String, String, String)> = Vec::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(msg) = v.get("message") else { continue };
        match msg.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("toolCall")
                            && let Some(name) = b.get("name").and_then(Value::as_str)
                        {
                            let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let args = b.get("arguments").map(format_tool_args).unwrap_or_default();
                            open.push((id, name.to_string(), args));
                        }
                    }
                }
            }
            Some("toolResult") => {
                if let Some(id) = msg.get("toolCallId").and_then(Value::as_str) {
                    open.retain(|(cid, _, _)| cid != id);
                } else {
                    open.clear();
                }
            }
            Some("user") => open.clear(),
            _ => {}
        }
    }
    open.pop().map(|(_, name, args)| (name, args))
}

/// Format `<name> <first 120 chars of args>` (or `none` if no tool call is running).
pub fn describe_running_tool(status: &Status, session_path: &Path) -> String {
    let from_session = pending_tool_from_session(session_path);
    match (&status.tool, from_session) {
        (Some(t), Some((sname, sargs))) if sname == t.name && !sargs.is_empty() => {
            format!("{} {sargs}", t.name)
        }
        (Some(t), _) => {
            let detail = t.detail.as_deref().map(compact_args).unwrap_or_default();
            if detail.is_empty() { t.name.clone() } else { format!("{} {detail}", t.name) }
        }
        (None, Some((sname, sargs))) => {
            if sargs.is_empty() { sname } else { format!("{sname} {sargs}") }
        }
        (None, None) => "none".to_string(),
    }
}

fn clear_track(paths: &Paths, name: &str) {
    let _ = fs::remove_file(paths.stall_state(name));
}

fn prune_orphan_tracks(paths: &Paths, names: &[String]) {
    let Ok(rd) = fs::read_dir(paths.stall_dir()) else { return };
    let keep: HashSet<&str> = names.iter().map(String::as_str).collect();
    for e in rd.flatten() {
        let fname = e.file_name();
        let Some(stem) = fname.to_str().and_then(|s| s.strip_suffix(".json")) else { continue };
        if !keep.contains(stem) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Check every non-skipped local worker in `names` for stalls at timestamp `now` (epoch ms).
/// Updates `$PERCH_HOME/stall/<name>.json` and returns alerts due now.
pub fn check_stalls<F>(
    paths: &Paths,
    dirs: &Dirs,
    skip: F,
    names: &[String],
    now: u64,
) -> Vec<StallAlert>
where
    F: Fn(&str) -> bool,
{
    prune_orphan_tracks(paths, names);
    let alert_min = stall_alert_minutes(&load_settings(paths));
    if alert_min == 0 {
        for n in names {
            if n != BOSS && !skip(n) {
                clear_track(paths, n);
            }
        }
        return Vec::new();
    }
    let threshold_ms = alert_min.saturating_mul(60_000);

    struct Candidate<'a> {
        name: &'a str,
        status: Status,
        session_file: String,
        size: u64,
        file_mtime: u64,
    }

    let mut cands = Vec::new();
    for name in names {
        if name == BOSS || skip(name) {
            continue;
        }
        let Some(status) = read_status(paths, name) else {
            clear_track(paths, name);
            continue;
        };
        if status.role != Role::Worker || status.state != State::Working {
            clear_track(paths, name);
            continue;
        }
        let Some(session_file) = status.session_file.clone().filter(|s| !s.is_empty()) else {
            continue;
        };
        let sf = Path::new(&session_file);
        let Ok(meta) = fs::metadata(sf) else { continue };
        let file_mtime = mtime_ms(sf);
        cands.push(Candidate {
            name,
            status,
            session_file,
            size: meta.len(),
            file_mtime,
        });
    }
    if cands.is_empty() {
        return Vec::new();
    }

    let cand_names: Vec<&str> = cands.iter().map(|c| c.name).collect();
    let bg_map: HashMap<String, perch_types::Background> = background::all(paths, dirs, &cand_names);

    let mut alerts = Vec::new();
    for c in cands {
        let has_bg = bg_map
            .get(c.name)
            .is_some_and(|b| b.jobs > 0 || b.queued_jobs > 0 || b.subagents > 0);
        let prev = read_json::<StallTrack>(&paths.stall_state(c.name));
        let mut next = match &prev {
            Some(p) if p.started == c.status.started && p.session_file == c.session_file => {
                if has_bg || c.size != p.last_size {
                    StallTrack {
                        started: c.status.started,
                        session_file: c.session_file.clone(),
                        last_size: c.size,
                        quiet_since: now,
                        last_alert_at: None,
                    }
                } else {
                    p.clone()
                }
            }
            _ => {
                let quiet_since = if has_bg {
                    now
                } else {
                    let tool_since = c.status.tool.as_ref().map_or(0, |t| t.since);
                    c.file_mtime
                        .max(c.status.started)
                        .max(c.status.updated)
                        .max(tool_since)
                        .min(now)
                };
                StallTrack {
                    started: c.status.started,
                    session_file: c.session_file.clone(),
                    last_size: c.size,
                    quiet_since,
                    last_alert_at: None,
                }
            }
        };

        if !has_bg {
            let quiet_ms = now.saturating_sub(next.quiet_since);
            let due = match next.last_alert_at {
                None => quiet_ms >= threshold_ms,
                Some(last) => quiet_ms >= threshold_ms && now.saturating_sub(last) >= REPEAT_ALERT_MS,
            };
            if due {
                let mins = (quiet_ms / 60_000).max(1);
                let tool = describe_running_tool(&c.status, Path::new(&c.session_file));
                let boss_text = format!(
                    "{} stalled: no session activity for {mins} min; running tool: {tool}",
                    c.name
                );
                let worker_text = format!(
                    "your tool call has been running {mins} min without output; abort and rerun with a timeout or in the background"
                );
                next.last_alert_at = Some(now);
                alerts.push(StallAlert {
                    name: c.name.to_string(),
                    minutes: mins,
                    tool,
                    boss_text,
                    worker_text,
                });
            }
        }

        if prev.as_ref() != Some(&next) {
            let _ = write_json(&paths.stall_state(c.name), &next);
        }
    }
    alerts
}

/// Deliver stall alerts to the boss inbox (or node outbox) and as urgent steering notes to each
/// stalled worker.
pub fn emit_stall_alerts(paths: &Paths, alerts: &[StallAlert]) {
    for a in alerts {
        let _ = send_msg(paths, BOSS, Msg::new(&a.name, MsgKind::Notify, a.boss_text.clone()));
        let mut wmsg = Msg::new("perch", MsgKind::Notify, a.worker_text.clone());
        wmsg.urgent = Some(true);
        let _ = send_msg(paths, &a.name, wmsg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::message_files;
    use perch_types::ActiveTool;
    use std::path::PathBuf;

    fn dirs_in(root: &Path) -> Dirs {
        Dirs {
            subagent_runs: root.join("subagents"),
            job_state: root.join("jobs"),
            job_units: Some(root.join("units")),
        }
    }

    fn seed_worker(paths: &Paths, name: &str, t0: u64, session: &Path, tool: Option<ActiveTool>) {
        let st = Status {
            name: name.into(),
            role: Role::Worker,
            state: State::Working,
            headline: "working".into(),
            milestones: vec![],
            completed: 0,
            started: t0,
            updated: t0,
            heartbeat: t0,
            pid: std::process::id(),
            tmux: Some(name.into()),
            model: None,
            thinking: None,
            cost: 0.0,
            tokens: 0,
            context: None,
            ctx_tokens: None,
            ctx_window: None,
            ctx_limit: None,
            compacted: None,
            activity: vec![],
            activity_at: t0,
            pending: vec![],
            session_file: Some(session.to_string_lossy().into_owned()),
            error: None,
            signal: None,
            tool,
            caps: None,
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

    fn write_session(path: &Path, cmd: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let line = serde_json::json!({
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
        fs::write(path, format!("{line}\n")).unwrap();
    }

    fn seed_running_job(dirs: &Dirs, agent: &str, name: &str) {
        let jdir = dirs.job_state.join(name);
        fs::create_dir_all(&jdir).unwrap();
        let unit = format!("agent-job-{name}.service");
        fs::write(
            jdir.join("meta"),
            format!("name={name}\nagent={agent}\nstate=running\nunit={unit}\nnotify=1\nstarted=100\n"),
        )
        .unwrap();
        let units = dirs.job_units.as_ref().unwrap();
        fs::create_dir_all(units).unwrap();
        std::os::unix::fs::symlink("inv-1", units.join(format!("invocation:{unit}"))).unwrap();
    }

    fn read_inbox(paths: &Paths, who: &str) -> Vec<Msg> {
        message_files(&paths.inbox(who))
            .into_iter()
            .filter_map(|f| read_json::<Msg>(&paths.inbox(who).join(f)))
            .collect()
    }

    #[test]
    fn stuck_worker_triggers_once_in_two_min_and_repeats_after_60_min() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("perch"));
        let dirs = dirs_in(tmp.path());
        write_json(&paths.settings(), &serde_json::json!({ "stallAlertMinutes": 1 })).unwrap();

        let sf: PathBuf = paths.session_dir("stuck").join("s.jsonl");
        let long_cmd = format!("ssh host python3 - <<PY\n{}\nPY", "x".repeat(200));
        write_session(&sf, &long_cmd);
        let t0 = mtime_ms(&sf);
        seed_worker(
            &paths,
            "stuck",
            t0,
            &sf,
            Some(ActiveTool { name: "bash".into(), since: t0, detail: Some("ssh host".into()) }),
        );

        let names = vec!["stuck".to_string()];
        // 30 s: below 1 min threshold
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 30_000).is_empty());

        // 65 s: triggers once
        let a1 = check_stalls(&paths, &dirs, |_| false, &names, t0 + 65_000);
        assert_eq!(a1.len(), 1);
        emit_stall_alerts(&paths, &a1);

        // 90 s and 120 s (2 min): still only 1 alert
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 90_000).is_empty());
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 120_000).is_empty());

        let boss_msgs = read_inbox(&paths, BOSS);
        assert_eq!(boss_msgs.len(), 1, "expected exactly 1 boss message in 2 min");
        assert_eq!(boss_msgs[0].kind, MsgKind::Notify);
        assert!(boss_msgs[0].text.starts_with("stuck stalled: no session activity for 1 min; running tool: bash ssh host python3 - <<PY "));
        let args_part = boss_msgs[0].text.split("running tool: bash ").nth(1).unwrap();
        assert_eq!(args_part.chars().count(), 120, "args must be truncated to 120 chars");

        let worker_msgs = read_inbox(&paths, "stuck");
        assert_eq!(worker_msgs.len(), 1);
        assert_eq!(worker_msgs[0].urgent, Some(true));
        assert_eq!(
            worker_msgs[0].text,
            "your tool call has been running 1 min without output; abort and rerun with a timeout or in the background"
        );

        // 59 min after first alert: still silent
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 65_000 + 59 * 60_000).is_empty());
        // 60 min after first alert: repeats once
        let a2 = check_stalls(&paths, &dirs, |_| false, &names, t0 + 65_000 + 60 * 60_000);
        assert_eq!(a2.len(), 1);
        assert_eq!(a2[0].minutes, 61);
    }

    #[test]
    fn worker_with_running_job_does_not_trigger() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("perch"));
        let dirs = dirs_in(tmp.path());
        write_json(&paths.settings(), &serde_json::json!({ "stallAlertMinutes": 1 })).unwrap();

        let sf = paths.session_dir("runner").join("s.jsonl");
        write_session(&sf, "job wait train");
        let t0 = mtime_ms(&sf);
        seed_worker(&paths, "runner", t0, &sf, None);
        seed_running_job(&dirs, "runner", "train");

        let names = vec!["runner".to_string()];
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 120_000).is_empty());
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 30 * 60_000).is_empty());
        assert!(read_inbox(&paths, BOSS).is_empty());
    }

    #[test]
    fn session_growth_resets_stall_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("perch"));
        let dirs = dirs_in(tmp.path());
        write_json(&paths.settings(), &serde_json::json!({ "stallAlertMinutes": 1 })).unwrap();

        let sf = paths.session_dir("active").join("s.jsonl");
        write_session(&sf, "cargo test");
        let t0 = mtime_ms(&sf);
        seed_worker(&paths, "active", t0, &sf, None);

        let names = vec!["active".to_string()];
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 40_000).is_empty());

        // Append a line at t0 + 50s -> clock resets to t0 + 50s
        let mut s = fs::read_to_string(&sf).unwrap();
        s.push_str("{\"type\":\"message\",\"id\":\"m2\",\"message\":{\"role\":\"toolResult\",\"toolCallId\":\"tc1\"}}\n");
        fs::write(&sf, s).unwrap();
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 50_000).is_empty());
        // At t0 + 90s (only 40s since growth), must NOT alert
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 90_000).is_empty());
        // At t0 + 115s (65s since growth), alerts
        let a = check_stalls(&paths, &dirs, |_| false, &names, t0 + 115_000);
        assert_eq!(a.len(), 1);
    }

    #[test]
    fn setting_zero_disables_stall_alerts() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("perch"));
        let dirs = dirs_in(tmp.path());
        write_json(&paths.settings(), &serde_json::json!({ "stallAlertMinutes": 0 })).unwrap();

        let sf = paths.session_dir("w").join("s.jsonl");
        write_session(&sf, "sleep 999");
        let t0 = mtime_ms(&sf);
        seed_worker(&paths, "w", t0, &sf, None);

        let names = vec!["w".to_string()];
        assert!(check_stalls(&paths, &dirs, |_| false, &names, t0 + 60 * 60_000).is_empty());
    }
}

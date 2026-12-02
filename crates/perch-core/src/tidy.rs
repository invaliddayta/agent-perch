//! Remove stillborn workers (dead or ended before doing real work) while preserving
//! mid-work dead workers, resumed workers, adopted sessions, and workers with open questions.

use crate::fs_util::{mtime_ms, now_ms, read_jsonl, read_text};
use crate::paths::Paths;
use crate::store::{agent_node, list_agents, live_status, open_questions};
use crate::tmux::{has_session, is_shell_command, kill_session, list_pane_commands};
use perch_types::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Mutex;

pub const STILLBORN_CALLS: usize = 5;
pub const STILLBORN_USD: f64 = 0.5;

pub fn stillborn_wait_ms() -> u64 {
    let mins = std::env::var("PERCH_STILLBORN_MIN").ok().and_then(|v| v.parse().ok());
    let mins: f64 = mins.unwrap_or(10.0);
    (mins * 60_000.0).max(0.0) as u64
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionWork {
    pub calls: usize,
    pub writes: usize,
}

/// Per agent: the session files' names and mtimes, and the work counted in them.
type WorkCache = Option<HashMap<String, (String, SessionWork)>>;
static WORK_CACHE: Mutex<WorkCache> = Mutex::new(None);

/// Count tool calls (and `edit`/`write` calls) in a worker's own session directory, cached by mtime.
pub fn session_work(paths: &Paths, name: &str) -> SessionWork {
    let dir = paths.session_dir(name);
    let mut files: Vec<String> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jsonl"))
        .collect();
    files.sort();
    let key: Vec<String> =
        files.iter().map(|f| format!("{f}:{}", mtime_ms(&dir.join(f)))).collect();
    let key = key.join(",");
    let cache_id = format!("{}\0{name}", paths.root.display());
    if let Ok(guard) = WORK_CACHE.lock()
        && let Some((k, w)) = guard.as_ref().and_then(|m| m.get(&cache_id))
        && *k == key
    {
        return *w;
    }
    fn str_at<'a>(v: &'a serde_json::Value, k: &str) -> Option<&'a str> {
        v.get(k).and_then(|v| v.as_str())
    }
    let mut out = SessionWork::default();
    for f in &files {
        for entry in read_jsonl::<serde_json::Value>(&dir.join(f), None) {
            let Some(msg) = entry.get("message").filter(|_| str_at(&entry, "type") == Some("message"))
            else {
                continue;
            };
            if str_at(msg, "role") != Some("assistant") {
                continue;
            }
            let content = msg.get("content").and_then(|v| v.as_array()).into_iter().flatten();
            for c in content.filter(|c| str_at(c, "type") == Some("toolCall")) {
                out.calls += 1;
                out.writes += matches!(str_at(c, "name"), Some("edit" | "write")) as usize;
            }
        }
    }
    if let Ok(mut guard) = WORK_CACHE.lock() {
        guard.get_or_insert_with(HashMap::new).insert(cache_id, (key, out));
    }
    out
}

fn own_session_file(paths: &Paths, s: &Status) -> bool {
    let prefix = format!("{}/", paths.session_dir(&s.name).display());
    s.session_file.as_ref().is_none_or(|sf| sf.starts_with(&prefix))
}

/// Gone without doing real work: dead or stopped, no milestone done, under cost/call thresholds,
/// local (not a node mirror), and using its own session directory (not adopted).
pub fn stillborn(paths: &Paths, s: &Status) -> bool {
    let gone = matches!(s.state, State::Dead | State::Stopped);
    if s.role != Role::Worker || s.name == BOSS || !gone {
        return false;
    }
    // A headline means it reported (a short task done without milestones is still work).
    if s.completed > 0
        || !s.headline.trim().is_empty()
        || s.cost >= STILLBORN_USD
        || agent_node(paths, &s.name).is_some()
        || !own_session_file(paths, s)
    {
        return false;
    }
    let w = session_work(paths, &s.name);
    w.calls <= STILLBORN_CALLS && w.writes == 0
}

fn stem(name: &str) -> String {
    crate::re!(r"-?v?\d+$").replace(name, "").into_owned()
}

/// Another worker started at or after `s` with the same name stem or identical non-empty brief.
pub fn replaced_by(paths: &Paths, s: &Status, all: &[Status]) -> Option<String> {
    let brief_of =
        |name: &str| read_text(&paths.brief(name)).map(|b| b.trim().to_string()).unwrap_or_default();
    let brief = brief_of(&s.name);
    let s_stem = stem(&s.name);
    all.iter()
        .filter(|o| o.name != s.name && o.name != BOSS && o.started >= s.started)
        .find(|o| stem(&o.name) == s_stem || (!brief.is_empty() && brief_of(&o.name) == brief))
        .map(|o| o.name.clone())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Removal {
    pub name: String,
    pub state: State,
    pub cost: f64,
    pub calls: usize,
    pub replaced_by: Option<String>,
    pub notice: String,
}

/// Remove stillborn workers: immediately if replaced, otherwise after `stillborn_wait_ms()`.
pub fn tidy_stillborn(paths: &Paths, now: Option<u64>) -> Vec<Removal> {
    let now = now.unwrap_or_else(now_ms);
    let wait = stillborn_wait_ms();
    let all: Vec<Status> =
        list_agents(paths).into_iter().filter_map(|n| live_status(paths, &n)).collect();
    let asked: HashSet<String> =
        open_questions(paths).into_iter().filter_map(|q| q.worker).collect();

    let mut out = Vec::new();
    for s in &all {
        if !stillborn(paths, s) || asked.contains(&s.name) {
            continue;
        }
        if mtime_ms(&paths.run_script(&s.name)) > s.updated.saturating_add(1000) {
            continue; // resumed since it went
        }
        let by = replaced_by(paths, s, &all);
        if by.is_none() && now.saturating_sub(s.updated) < wait {
            continue;
        }
        if let Some(ref sess) = s.tmux
            && has_session(sess)
        {
            let panes = list_pane_commands(sess).unwrap_or_default();
            if panes.len() != 1 || !is_shell_command(&panes[0]) {
                continue; // someone is using it
            }
        }
        // Re-check right before removing: a resume may have started meanwhile.
        let again = live_status(paths, &s.name);
        if again.as_ref().map(|a| (a.state, a.pid)) != Some((s.state, s.pid))
            || mtime_ms(&paths.run_script(&s.name)) > s.updated.saturating_add(1000)
        {
            continue;
        }
        let calls = session_work(paths, &s.name).calls;
        if let Some(ref sess) = s.tmux
            && has_session(sess)
        {
            let _ = kill_session(sess);
        }
        let _ = fs::remove_dir_all(paths.agent(&s.name));
        let how =
            if s.state == State::Dead { "died at startup" } else { "was ended before it started" };
        let plural = if calls == 1 { "" } else { "s" };
        let (rep_part, tail) = match &by {
            Some(r) => (format!(" and {r} replaced it"), ""),
            None => (String::new(), " If it is still wanted, spawn it again (the name is free)."),
        };
        let notice = format!(
            "Removed worker {}: it {how} ({calls} tool call{plural}, ${:.2}, no milestone done){rep_part}. Nothing of its work was lost.{tail}",
            s.name, s.cost
        );
        let (name, state, cost) = (s.name.clone(), s.state, s.cost);
        out.push(Removal { name, state, cost, calls, replaced_by: by, notice });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dead::mark_dead;
    use crate::fs_util::{write_json, write_text};
    use crate::store::{is_archived, message_files, read_status, send_msg};
    use std::process::Command;
    use tempfile::tempdir;

    fn set_mtime(path: &std::path::Path, ms: u64) {
        let secs = (ms / 1000) as libc::time_t;
        let usecs = ((ms % 1000) * 1000) as libc::suseconds_t;
        let times = [
            libc::timeval { tv_sec: secs, tv_usec: usecs },
            libc::timeval { tv_sec: secs, tv_usec: usecs },
        ];
        let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes()).unwrap();
        unsafe {
            libc::utimes(cpath.as_ptr(), times.as_ptr());
        }
    }

    #[test]
    fn tidy_all_ten_scenarios() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());

        // Use a real dead PID (child that immediately exits) and current PID as live PID.
        let mut child = Command::new("true").spawn().unwrap();
        let gone = child.id();
        let _ = child.wait();
        let live = std::process::id();
        let t = now_ms();
        let h: u64 = 3_600_000;

        let make_agent = |name: &str,
                          state: State,
                          pid: u32,
                          started: u64,
                          updated: u64,
                          completed: usize,
                          cost: f64,
                          calls: usize,
                          edits: usize,
                          custom_session: Option<String>| {
            let file = paths.session_dir(name).join("s.jsonl");
            let mut lines = vec![serde_json::json!({
                "type": "session", "version": 3, "id": name, "cwd": tmp.path().to_string_lossy()
            })];
            for i in 0..calls {
                lines.push(serde_json::json!({
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": [{ "type": "toolCall", "name": if i < edits { "edit" } else { "bash" }, "arguments": {} }]
                    }
                }));
            }
            let body = lines
                .into_iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            write_text(&file, &body).unwrap();
            let sf = custom_session.unwrap_or_else(|| file.to_string_lossy().into_owned());
            let st = Status {
                name: name.into(),
                role: if name == BOSS { Role::Boss } else { Role::Worker },
                state,
                headline: String::new(),
                milestones: vec!["a".into(), "b".into()],
                completed,
                started,
                updated,
                heartbeat: updated,
                pid,
                tmux: None,
                model: Some("test/model".into()),
                thinking: None,
                cost,
                tokens: 1000,
                context: None,
                ctx_tokens: None,
                ctx_window: None,
                ctx_limit: None,
                compacted: None,
                activity: vec![],
                activity_at: t,
                pending: vec![],
                session_file: Some(sf),
                error: None,
                signal: None,
                tool: None,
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
            write_text(&paths.brief(name), &format!("# {name}\nDo the {name} thing.\n")).unwrap();
            write_text(&paths.run_script(name), "#!/bin/bash\n").unwrap();
            set_mtime(&paths.run_script(name), started);
        };

        make_agent("boss", State::Idle, live, t, t, 0, 0.04, 0, 0, None);
        // 1. died at startup, replaced by alpha2 -> removed at once
        make_agent("alpha", State::Working, gone, t - 60_000, t - 60_000, 0, 0.04, 1, 0, None);
        make_agent("alpha2", State::Working, live, t, t, 0, 0.04, 3, 0, None);
        // 2. died at startup, unreplaced -> waits 10 min
        make_agent("beta", State::Working, gone, t - 60_000, t - 60_000, 0, 0.04, 2, 0, None);
        // 3. died mid-work (edits, $2.40) -> stays
        make_agent("gamma", State::Working, gone, t - 60_000, t - 60_000, 0, 2.4, 12, 3, None);
        // 3b. died with milestone done -> stays
        make_agent("gamma2", State::Working, gone, t - 60_000, t - 60_000, 1, 0.04, 2, 0, None);
        // 4. ended 30h ago -> archived
        make_agent("delta", State::Stopped, gone, t - 31 * h, t - 30 * h, 2, 7.0, 40, 8, None);
        // 5. ended 30h ago with open question -> not archived
        make_agent("epsilon", State::Stopped, gone, t - 31 * h, t - 30 * h, 2, 3.0, 30, 2, None);
        write_json(
            &paths.question("q1"),
            &Question {
                id: "q1".into(),
                ts: t,
                worker: Some("epsilon".into()),
                question: "Keep it?".into(),
                options: None,
                context: None,
                answered: None,
            },
        )
        .unwrap();
        // 6. ended 2h ago -> in view
        make_agent("zeta", State::Stopped, gone, t - 3 * h, t - 2 * h, 2, 3.0, 30, 2, None);
        // 7. ended right after spawn before pi handled end -> stopped, not dead
        make_agent("eta", State::Working, gone, t - 60_000, t - 60_000, 0, 0.04, 0, 0, None);
        send_msg(
            &paths,
            "eta",
            Msg {
                from: BOSS.into(),
                kind: MsgKind::End,
                ..Default::default()
            },
        )
        .unwrap();
        // 8. died at startup but resumed since (run.sh newer) -> not removed
        make_agent("theta", State::Dead, gone, t - 25 * 60_000, t - 20 * 60_000, 0, 0.04, 0, 0, None);
        set_mtime(&paths.run_script("theta"), t);
        // 9. adopted session outside agent dir -> never removed
        make_agent(
            "iota",
            State::Working,
            gone,
            t - 60_000,
            t - 60_000,
            0,
            0.04,
            0,
            0,
            Some(tmp.path().join("elsewhere.jsonl").to_string_lossy().into_owned()),
        );
        // 10. ended long ago without doing anything -> removed at once
        make_agent("kappa", State::Stopped, gone, t - 31 * h, t - 30 * h, 0, 0.1, 1, 0, None);
        // 11. the same, but it reported ("smoke ok", finished, no milestones) -> kept
        make_agent("lambda", State::Stopped, gone, t - 31 * h, t - 30 * h, 0, 0.1, 1, 0, None);
        let mut lambda = read_status(&paths, "lambda").unwrap();
        lambda.headline = "smoke ok".into();
        write_json(&paths.status("lambda"), &lambda).unwrap();

        let check_names: Vec<String> = [
            "alpha", "alpha2", "beta", "gamma", "gamma2", "eta", "theta", "iota",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let deaths = mark_dead(&paths, |_| false, &check_names);
        let mut died: Vec<String> = deaths.into_iter().map(|d| d.name).collect();
        died.sort();
        assert_eq!(died, vec!["alpha", "beta", "gamma", "gamma2", "iota"]);
        assert_eq!(read_status(&paths, "eta").unwrap().state, State::Stopped);
        assert!(message_files(&paths.inbox("eta")).is_empty());

        let now1 = tidy_stillborn(&paths, Some(t));
        let mut removed1: Vec<String> = now1.iter().map(|r| r.name.clone()).collect();
        removed1.sort();
        assert_eq!(removed1, vec!["alpha", "kappa"]);
        let alpha = now1.iter().find(|r| r.name == "alpha").unwrap();
        assert_eq!(alpha.replaced_by.as_deref(), Some("alpha2"));
        assert!(alpha.notice.contains("alpha2 replaced it"));
        assert!(!paths.agent("alpha").exists());
        assert!(!paths.agent("kappa").exists());
        assert!(paths.agent("lambda").exists(), "a worker that reported is never stillborn");
        assert!(paths.agent("beta").exists());
        assert!(paths.agent("eta").exists());

        let aged = tidy_stillborn(&paths, Some(t + 11 * 60_000));
        let mut removed2: Vec<String> = aged.into_iter().map(|r| r.name.clone()).collect();
        removed2.sort();
        assert_eq!(removed2, vec!["beta", "eta"]);
        assert!(paths.agent("gamma").exists());
        assert!(paths.agent("gamma2").exists());
        assert!(paths.agent("theta").exists());
        assert!(paths.agent("iota").exists());

        // Archival checks
        let qs = open_questions(&paths);
        assert!(is_archived(&live_status(&paths, "delta").unwrap(), &qs, t));
        assert!(!is_archived(&live_status(&paths, "epsilon").unwrap(), &qs, t));
        assert!(!is_archived(&live_status(&paths, "zeta").unwrap(), &qs, t));

        // End an already-dead worker without discarding other pending messages
        let end_m = send_msg(
            &paths,
            "gamma",
            Msg {
                from: BOSS.into(),
                kind: MsgKind::End,
                ..Default::default()
            },
        )
        .unwrap();
        let later = send_msg(
            &paths,
            "gamma",
            Msg {
                from: BOSS.into(),
                kind: MsgKind::Message,
                text: "keep for a resume".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(mark_dead(&paths, |_| false, &["gamma".into()]).is_empty());
        let ended = read_status(&paths, "gamma").unwrap();
        assert_eq!(ended.state, State::Stopped);
        assert!(ended.error.is_none());
        assert!(ended.updated >= end_m.ts);
        assert_eq!(
            message_files(&paths.inbox("gamma")),
            vec![format!("{}-{}.json", later.ts, later.id)]
        );
    }
}

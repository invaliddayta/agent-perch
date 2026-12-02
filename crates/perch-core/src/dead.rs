//! Agents whose pi vanished without a clean shutdown.
//! Shared by the dashboard (local agents) and `perch remote sync` (node agents).

use crate::fs_util::{
    append_jsonl, boot_time_ms, is_running, mtime_ms, now_ms, read_json, utc_fmt, write_json,
};
use crate::launch::previous_launch;
use crate::paths::Paths;
use crate::store::{ended_status, mailbox, open_questions, pending_ends, read_status, write_receipt};
use crate::tmux::has_session;
use chrono::DateTime;
use perch_types::*;
use std::fs;
use std::process::Command;

pub fn hostname() -> String {
    let proc = fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string());
    proc.ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string()))
}

/// Lines of the user journal that report the OOM killer near `ts_ms`.
pub fn oom_near(ts_ms: u64) -> Vec<String> {
    let sec = (ts_ms as f64 / 1000.0).round() as i64;
    let since = format!("@{}", sec - 5);
    let until = format!("@{}", sec + 180);
    let Ok(out) = Command::new("journalctl")
        .args(["--user", "--no-pager", "-o", "short-iso-precise", "--since", &since, "--until", &until])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("OOM killer") || l.contains("oom-kill"))
        .map(ToString::to_string)
        .collect()
}

fn parse_journal_ts_ms(line: &str) -> Option<i64> {
    let first = line.split_whitespace().next()?;
    DateTime::parse_from_rfc3339(first).ok().map(|dt| dt.timestamp_millis())
}

fn line_hhmm(line: &str) -> &str {
    line.get(11..16).unwrap_or("??:??")
}

/// Pure, testable core of `death_reason`.
pub fn death_reason_with(
    st: &Status,
    boot_ms: Option<u64>,
    host: &str,
    exit_info: Option<ExitInfo>,
    oom_lines: &[String],
    tmux_alive: bool,
) -> String {
    if let Some(boot) = boot_ms
        && boot > 0
        && st.heartbeat < boot
    {
        let t = utc_fmt(boot, "%Y-%m-%d %H:%M");
        let sig_part = st.signal.as_ref().map(|sig| format!(" and was shut down with {sig}"));
        let sig_part = sig_part.unwrap_or_default();
        return format!("{host} restarted (up again since {t} UTC); pi was running before that{sig_part}");
    }

    let mut why: Vec<String> = Vec::new();
    let exited = exit_info.filter(|ex| ex.ts >= st.started);
    let scope_needle = format!("perch-{}-", st.name);

    let ooms: Vec<&String> = oom_lines
        .iter()
        .filter(|l| l.contains(&scope_needle) || l.contains("tmux-spawn-"))
        .filter(|l| {
            parse_journal_ts_ms(l).is_some_and(|at| match &exited {
                Some(ex) => (ex.ts as i64 - at).abs() < 1500,
                None => at - (st.heartbeat as i64) < 60_000,
            })
        })
        .collect();

    if let Some(own_line) = ooms.iter().find(|l| l.contains(&scope_needle)) {
        why.push(format!("the out-of-memory killer killed it ({} UTC)", line_hhmm(own_line)));
    } else if let Some(first_oom) = ooms.first() {
        let at = line_hhmm(first_oom);
        let extra = if first_oom.contains("tmux-spawn") { ", which took a whole tmux session" } else { "" };
        why.push(format!("probably the out-of-memory killer: the journal shows an OOM kill at {at} UTC{extra}"));
    }

    if let Some(sig) = &st.signal {
        let extra = if sig == "SIGHUP" { " (its terminal went away)" } else { "" };
        why.push(format!("pi was shut down with {sig}{extra}"));
    } else if let Some(ex) = &exited {
        why.push(match ex.code {
            137 => "pi was killed with SIGKILL".to_string(),
            143 => "pi was killed with SIGTERM".to_string(),
            0 if ex.ts.saturating_sub(st.started) < 15_000 && st.headline.trim().is_empty() => {
                "pi exited within seconds of startup with code 0".to_string()
            }
            code => format!("pi exited with code {code}"),
        });
    }

    if ooms.is_empty() && exited.is_none() && st.signal.is_none() {
        why.push("its process disappeared without shutting down".to_string());
    }

    match &st.tmux {
        Some(t) if tmux_alive => why.push(format!("its tmux session {t} is still open")),
        Some(t) => why.push(format!("its tmux session {t} is gone")),
        None => why.push("its tmux session is gone".to_string()),
    }

    why.join("; ")
}

/// Why an agent's pi is gone, as far as we can tell.
pub fn death_reason(paths: &Paths, st: &Status) -> String {
    let boot = boot_time_ms();
    let host = hostname();
    let ex = read_json::<ExitInfo>(&paths.exit_info(&st.name));
    let rebooted = boot.is_some_and(|b| b > 0 && st.heartbeat < b);
    let ooms = if rebooted { Vec::new() } else { oom_near(st.heartbeat) };
    let tmux_alive = st.tmux.as_deref().is_some_and(has_session);
    death_reason_with(st, boot, &host, ex, &ooms, tmux_alive)
}

#[derive(Debug, Clone)]
pub struct Death {
    pub name: String,
    pub reason: String,
    pub rebooted: bool,
    pub was: Status,
    pub notice: String,
    /// Its work was finished and nothing waited for it: it was ended instead of marked dead, and
    /// the boss is not woken.
    pub auto_ended: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EndIntent {
    ts: u64,
}

/// Perch is about to shut `name` down on purpose (`end`): written before its pi goes, so the
/// SIGHUP or exit that follows reads as ended, not dead.
pub fn record_end_intent(paths: &Paths, name: &str, ts: u64) {
    let _ = write_json(&paths.end_intent(name), &EndIntent { ts });
}

/// Read the timestamp of the last recorded `end` intent for `name`, if present.
pub fn read_end_intent_ts(paths: &Paths, name: &str) -> Option<u64> {
    read_json::<EndIntent>(&paths.end_intent(name)).map(|i| i.ts)
}

/// Clear any prior `end` intent when `name` is resumed so a pending delayed `close_tmux` kill
/// from the ended run is canceled and an immediate crash on the new run is reported as dead.
pub fn clear_end_intent(paths: &Paths, name: &str) {
    let _ = fs::remove_file(paths.end_intent(name));
}

/// When perch ended this run of the agent on purpose (an intent from before `since` is stale).
fn end_intent_since(paths: &Paths, name: &str, since: u64) -> Option<u64> {
    read_end_intent_ts(paths, name).filter(|&ts| ts >= since)
}

/// When perch ended this run of the agent on purpose (an intent from before it started is stale).
pub fn end_intent(paths: &Paths, st: &Status) -> Option<u64> {
    end_intent_since(paths, &st.name, st.started)
}

fn startup_exit_reason(code: i32, tmux: Option<&str>, tmux_alive: bool, resumed: bool) -> String {
    let when = if resumed { "after resume" } else { "at startup" };
    let how = match code {
        0 => format!("pi exited immediately {when} with code 0 before connecting (empty or broken launcher?)"),
        137 => format!("pi was killed with SIGKILL {when} before connecting"),
        143 => format!("pi was killed with SIGTERM {when} before connecting"),
        c => format!("pi exited {when} with code {c} before connecting"),
    };
    let sess = match tmux {
        Some(t) if tmux_alive => format!("its tmux session {t} is still open"),
        Some(t) => format!("its tmux session {t} is gone"),
        None => "its tmux session is gone".to_string(),
    };
    format!("{how}; {sess}")
}

fn startup_status(paths: &Paths, name: &str, started: u64, ex_ts: u64, updated: u64, state: State, error: Option<String>) -> Status {
    let prev = previous_launch(paths, name);
    Status {
        name: name.to_string(),
        role: Role::Worker,
        state,
        headline: String::new(),
        milestones: vec![],
        completed: 0,
        started,
        updated,
        heartbeat: ex_ts,
        pid: 0,
        tmux: Some(name.to_string()),
        model: (!prev.choice.model.is_empty()).then_some(prev.choice.model),
        thinking: (!prev.choice.thinking.is_empty()).then_some(prev.choice.thinking),
        cost: 0.0,
        tokens: 0,
        context: None,
        ctx_tokens: None,
        ctx_window: None,
        ctx_limit: None,
        compacted: None,
        activity: vec![],
        activity_at: 0,
        pending: vec![],
        session_file: None,
        error,
        signal: None,
        tool: None,
        caps: None,
        where_dir: None,
        node: None,
        identity: prev.identity,
        offline: None,
        routine: prev.routine.then_some(true),
        archived: None,
        mail: None,
        background: None,
        subagent_cost: None,
    }
}

/// The worker's last report said its work was finished: state done, all milestones done, or a
/// headline that starts with "Done".
pub fn was_finished(st: &Status) -> bool {
    let all_done = !st.milestones.is_empty() && st.completed >= st.milestones.len();
    let done_headline = st.headline.trim_start().get(..4).is_some_and(|w| w.eq_ignore_ascii_case("done"));
    st.state == State::Done || all_done || done_headline
}

/// The boss's next step for a worker whose pi is gone (finished: end; else resume).
pub fn death_advice(st: &Status) -> &'static str {
    if was_finished(st) {
        "Its work was finished: end it (no resume needed)."
    } else {
        "Unfinished: resume it (its conversation is kept) and tell it what happened."
    }
}

/// Mark agents dead whose pi is gone without a clean shutdown (once: status becomes `dead`).
/// Honors pending `end` messages in `inbox/` or `picked/` by marking `stopped` instead.
pub fn mark_dead<F>(paths: &Paths, skip: F, names: &[String]) -> Vec<Death>
where
    F: Fn(&str) -> bool,
{
    let boot = boot_time_ms().unwrap_or(0);
    let mut out = Vec::new();
    for name in names {
        if skip(name) {
            continue;
        }
        let Some(st) = read_status(paths, name) else {
            // Worker's pi exited before ext-bridge ever wrote status.json (e.g. 0-byte or
            // broken launcher, or immediate crash/signal at startup).
            if name == BOSS {
                continue;
            }
            let Some(ex) = read_json::<ExitInfo>(&paths.exit_info(name)) else {
                continue;
            };
            let run_mtime = mtime_ms(&paths.run_script(name));
            if run_mtime == 0 || ex.ts.saturating_add(1000) < run_mtime {
                continue;
            }
            if read_status(paths, name).is_some() {
                continue;
            }
            let t = now_ms();
            let updated = t.max(ex.ts);
            let ends = pending_ends(&[paths.inbox(name), paths.picked(name)]);
            let intent = end_intent_since(paths, name, run_mtime.saturating_sub(1000));
            if !ends.is_empty() || intent.is_some() {
                let st = startup_status(paths, name, run_mtime, ex.ts, updated, State::Stopped, None);
                let _ = write_json(&paths.status(name), &st);
                let event = AgentEvent { ts: t, state: State::Stopped, headline: String::new() };
                let _ = append_jsonl(&paths.events(name), &event);
                for (file, msg) in ends {
                    write_receipt(paths, name, &msg.id, "landed", Some("worker was already gone".to_string()));
                    let _ = fs::remove_file(file);
                }
                continue;
            }
            let reason = startup_exit_reason(ex.code, Some(name), has_session(name), false);
            let dead_status =
                startup_status(paths, name, run_mtime, ex.ts, updated, State::Dead, Some(reason.clone()));
            let _ = write_json(&paths.status(name), &dead_status);
            let event = AgentEvent { ts: t, state: State::Dead, headline: String::new() };
            let _ = append_jsonl(&paths.events(name), &event);
            let notice = format!(
                "Worker failed at startup: {reason}. Check the pi launcher and its tmux pane; spawn or resume once fixed."
            );
            out.push(Death { name: name.clone(), reason, rebooted: false, was: dead_status, notice, auto_ended: false });
            continue;
        };
        if is_running(st.pid, st.started) {
            continue;
        }
        // A stopped/dead worker that was resumed (new run.sh) and exited before the new pi
        // wrote its status.json (e.g. killed by SIGTERM or broken launcher on resume).
        if matches!(st.state, State::Stopped | State::Dead) && name != BOSS {
            let run_mtime = mtime_ms(&paths.run_script(name));
            if run_mtime > st.updated.saturating_add(1000)
                && let Some(ex) = read_json::<ExitInfo>(&paths.exit_info(name))
                    .filter(|e| e.ts > st.updated.saturating_add(1000) && e.ts.saturating_add(1000) >= run_mtime)
            {
                if read_status(paths, name)
                    .is_none_or(|c| c.pid != st.pid || c.started != st.started || c.updated != st.updated)
                {
                    continue;
                }
                let t = now_ms();
                let updated = t.max(ex.ts);
                let ends = pending_ends(&[paths.inbox(name), paths.picked(name)]);
                let intent = end_intent_since(paths, name, run_mtime.saturating_sub(1000));
                if !ends.is_empty() || intent.is_some() {
                    let _ = write_json(&paths.status(name), &ended_status(st.clone(), updated));
                    for (file, msg) in ends {
                        write_receipt(paths, name, &msg.id, "landed", Some("worker was already gone".to_string()));
                        let _ = fs::remove_file(file);
                    }
                    continue;
                }
                let tmux_alive = st.tmux.as_deref().is_some_and(has_session);
                let reason = startup_exit_reason(ex.code, st.tmux.as_deref(), tmux_alive, true);
                let dead_status = Status {
                    state: State::Dead,
                    error: Some(reason.clone()),
                    updated,
                    ..st.clone()
                };
                let _ = write_json(&paths.status(name), &dead_status);
                let event = AgentEvent { ts: t, state: State::Dead, headline: st.headline.clone() };
                let _ = append_jsonl(&paths.events(name), &event);
                let notice = format!(
                    "Resume failed: {reason}. It was {}: \"{}\". Check its tmux pane before resuming again.",
                    st.state.as_str(),
                    st.headline
                );
                out.push(Death { name: name.clone(), reason, rebooted: false, was: st, notice, auto_ended: false });
                continue;
            }
        }
        if st.state == State::Stopped {
            continue;
        }
        let reason = (st.state != State::Dead).then(|| death_reason(paths, &st));
        let rebooted = boot > 0 && st.heartbeat < boot;
        let t = now_ms();

        // A resumed pi may have written its new status meanwhile.
        if read_status(paths, name).is_none_or(|c| c.pid != st.pid || c.started != st.started) {
            continue;
        }

        // Ended on purpose, and its terminal closed before pi got to the end (or ended after
        // already dead): mark stopped and clear only the end messages.
        let ends = pending_ends(&[paths.inbox(name), paths.picked(name)]);
        let intent = end_intent(paths, &st);
        if !ends.is_empty() || intent.is_some() {
            let updated = if st.state == State::Dead {
                ends.iter().map(|(_, m)| m.ts).chain(intent).fold(st.updated, u64::max)
            } else {
                t
            };
            let _ = write_json(&paths.status(name), &ended_status(st.clone(), updated));
            let event = AgentEvent { ts: t, state: State::Stopped, headline: st.headline.clone() };
            let _ = append_jsonl(&paths.events(name), &event);
            for (file, msg) in ends {
                write_receipt(paths, name, &msg.id, "landed", Some("worker was already gone".to_string()));
                let _ = fs::remove_file(file);
            }
            continue;
        }

        let Some(reason) = reason else {
            continue;
        };
        // Finished and settled (its done report already reached the boss), with no mail or open
        // question waiting: nothing is lost, so end it rather than wake the boss.
        let idle_done = st.state == State::Done
            && mailbox(paths, name).is_empty()
            && !open_questions(paths).iter().any(|q| q.worker.as_deref() == Some(name.as_str()));
        if idle_done {
            let _ = write_json(&paths.status(name), &ended_status(st.clone(), t));
            let event = AgentEvent { ts: t, state: State::Stopped, headline: st.headline.clone() };
            let _ = append_jsonl(&paths.events(name), &event);
            let notice = format!("Its pi is gone after it finished: {reason}. Ended it.");
            out.push(Death { name: name.clone(), reason, rebooted, was: st, notice, auto_ended: true });
            continue;
        }
        let dead_status =
            Status { state: State::Dead, error: Some(reason.clone()), updated: t, ..st.clone() };
        let _ = write_json(&paths.status(name), &dead_status);
        let event = AgentEvent { ts: t, state: State::Dead, headline: st.headline.clone() };
        let _ = append_jsonl(&paths.events(name), &event);
        let progress = if st.milestones.is_empty() {
            String::new()
        } else {
            format!(" ({}/{} milestones)", st.completed, st.milestones.len())
        };
        let restart = if rebooted { " Nothing restarts workers by itself after a restart." } else { "" };
        let notice = format!(
            "Its pi is gone: {reason}. It was {}{progress}: \"{}\".{restart} {}",
            st.state.as_str(),
            st.headline,
            death_advice(&st)
        );
        out.push(Death { name: name.clone(), reason, rebooted, was: st, notice, auto_ended: false });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_status(name: &str) -> Status {
        Status {
            name: name.into(),
            role: Role::Worker,
            state: State::Working,
            headline: "working".into(),
            milestones: vec![],
            completed: 0,
            started: 1_700_000_000_000,
            updated: 1_700_000_010_000,
            heartbeat: 1_700_000_010_000,
            pid: 999_999,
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
            activity_at: 0,
            pending: vec![],
            session_file: None,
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
        }
    }

    #[test]
    fn death_reason_covers_reboot_oom_signal_exit_and_disappear() {
        let mut st = sample_status("w1");
        // Reboot
        let r = death_reason_with(&st, Some(1_700_000_060_000), "box", None, &[], false);
        assert!(r.contains("box restarted") && r.contains("UTC); pi was running before that"));

        // SIGKILL + own scope OOM
        let ex = Some(ExitInfo {
            code: 137,
            ts: 1_700_000_011_000,
        });
        let oom = vec![
            "2023-11-14T22:13:31.200000+00:00 box systemd[1]: perch-w1-123.scope: A process of this unit has been killed by the OOM killer.".to_string()
        ];
        let r_oom = death_reason_with(&st, Some(1_600_000_000_000), "box", ex, &oom, true);
        assert!(r_oom.contains("out-of-memory killer killed it (22:13 UTC)"));
        assert!(r_oom.contains("SIGKILL"));
        assert!(r_oom.contains("tmux session w1 is still open"));

        // SIGHUP
        st.signal = Some("SIGHUP".into());
        let r_hup = death_reason_with(&st, Some(1_600_000_000_000), "box", None, &[], false);
        assert!(r_hup.contains("SIGHUP (its terminal went away)"));
        assert!(r_hup.contains("tmux session w1 is gone"));

        // Disappeared
        st.signal = None;
        let r_dis = death_reason_with(&st, Some(1_600_000_000_000), "box", None, &[], false);
        assert!(r_dis.contains("process disappeared without shutting down"));
    }

    #[test]
    fn finished_means_done_state_all_milestones_or_done_headline() {
        let mut st = sample_status("w1");
        assert!(!was_finished(&st));
        st.milestones = vec!["a".into(), "b".into()];
        st.completed = 1;
        assert!(!was_finished(&st) && death_advice(&st).starts_with("Unfinished: resume"));
        st.completed = 2;
        assert!(was_finished(&st) && death_advice(&st).contains("end it (no resume needed)"));
        st.completed = 0;
        st.headline = "  done: report in REPORT.md".into();
        assert!(was_finished(&st));
        st.headline = "Doing the thing".into();
        assert!(!was_finished(&st));
        st.state = State::Done;
        assert!(was_finished(&st));
    }

    /// Regression test: `end(close_tmux)` -> SIGHUP must never become dead + a failure wake.
    /// real deaths: finished -> end it (settled done: ended without a wake), unfinished -> resume.
    #[test]
    fn intended_end_is_ended_and_deaths_carry_the_rule() {
        use crate::store::send_msg;
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let mut child = Command::new("true").spawn().unwrap();
        let gone = child.id();
        let _ = child.wait();
        let t = now_ms();
        let put = |name: &str, f: &dyn Fn(&mut Status)| {
            let mut st = sample_status(name);
            st.pid = gone;
            st.started = t - 60_000;
            st.heartbeat = t - 1000;
            st.updated = t - 1000;
            st.milestones = vec!["a".into(), "b".into()];
            f(&mut st);
            write_json(&paths.status(name), &st).unwrap();
        };
        // Ended on purpose; the abort set it idle and the SIGHUP of the closed tmux was recorded.
        put("ended", &|s| {
            s.state = State::Idle;
            s.signal = Some("SIGHUP".into());
        });
        record_end_intent(&paths, "ended", t - 5000);
        // An intent from an earlier run does not count.
        put("stale", &|s| s.state = State::Working);
        record_end_intent(&paths, "stale", t - 120_000);
        // Died idle with all milestones done -> boss told to end it.
        put("finished", &|s| {
            s.state = State::Idle;
            s.completed = 2;
        });
        // Died after its done report settled, nothing waiting -> ended without a wake.
        put("settled", &|s| {
            s.state = State::Done;
            s.completed = 2;
        });
        // The same, but a boss message waits for it -> not auto-ended.
        put("mail", &|s| {
            s.state = State::Done;
            s.completed = 2;
        });
        send_msg(&paths, "mail", Msg::new(BOSS, MsgKind::Message, "one more thing")).unwrap();

        let names: Vec<String> =
            ["ended", "stale", "finished", "settled", "mail"].iter().map(|s| s.to_string()).collect();
        let deaths = mark_dead(&paths, |_| false, &names);
        let by = |n: &str| deaths.iter().find(|d| d.name == n);
        assert!(by("ended").is_none(), "an intended end is no death");
        let ended = read_status(&paths, "ended").unwrap();
        assert_eq!(ended.state, State::Stopped);
        assert!(by("stale").is_some_and(|d| !d.auto_ended && d.notice.contains("Unfinished: resume it")));
        assert!(by("finished").is_some_and(|d| !d.auto_ended && d.notice.contains("Its work was finished: end it")));
        assert!(by("finished").unwrap().notice.contains("(2/2 milestones)"));
        assert!(by("settled").is_some_and(|d| d.auto_ended));
        assert_eq!(read_status(&paths, "settled").unwrap().state, State::Stopped);
        assert!(by("mail").is_some_and(|d| !d.auto_ended && d.notice.contains("end it")));
        assert_eq!(read_status(&paths, "mail").unwrap().state, State::Dead);
        assert!(mark_dead(&paths, |_| false, &names).is_empty(), "told once");

        // `end` on the dead worker (intent + end message) moves it to ended.
        record_end_intent(&paths, "stale", now_ms());
        send_msg(&paths, "stale", Msg::new(BOSS, MsgKind::End, String::new())).unwrap();
        assert!(mark_dead(&paths, |_| false, &names).is_empty());
        let st = read_status(&paths, "stale").unwrap();
        assert!(st.state == State::Stopped && st.error.is_none());
    }

    #[test]
    fn startup_exit_without_status_and_failed_resume_alert_boss_once() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let t = now_ms();

        // 1. Fresh worker whose 0-byte pi exited with code 0 before ext-bridge ever wrote status.json.
        fs::create_dir_all(paths.agent("zero")).unwrap();
        fs::write(paths.run_script("zero"), "#!/usr/bin/env bash\nexport PERCH_IDENTITY='none'\n").unwrap();
        write_json(&paths.exit_info("zero"), &ExitInfo { code: 0, ts: t + 50 }).unwrap();

        let deaths = mark_dead(&paths, |_| false, &["zero".into()]);
        assert_eq!(deaths.len(), 1);
        assert!(deaths[0].notice.contains("failed at startup"));
        assert!(deaths[0].reason.contains("code 0 before connecting"));
        let st = read_status(&paths, "zero").unwrap();
        assert_eq!(st.state, State::Dead);
        assert_eq!(st.identity, Some(Identity::none()));
        // Told once: subsequent ticks do not re-emit.
        assert!(mark_dead(&paths, |_| false, &["zero".into()]).is_empty());

        // 2. Stopped worker resumed later, immediately killed with SIGTERM (code 143) before connecting.
        let mut child = Command::new("true").spawn().unwrap();
        let gone = child.id();
        let _ = child.wait();
        let mut prev = sample_status("resumed");
        prev.state = State::Stopped;
        prev.pid = gone;
        prev.started = t - 120_000;
        prev.updated = t - 60_000;
        prev.heartbeat = t - 60_000;
        write_json(&paths.status("resumed"), &prev).unwrap();
        fs::write(paths.run_script("resumed"), "#!/usr/bin/env bash\n").unwrap();
        write_json(&paths.exit_info("resumed"), &ExitInfo { code: 143, ts: t + 50 }).unwrap();

        let deaths = mark_dead(&paths, |_| false, &["resumed".into()]);
        assert_eq!(deaths.len(), 1);
        assert!(deaths[0].notice.contains("Resume failed"));
        assert!(deaths[0].reason.contains("SIGTERM after resume before connecting"));
        assert_eq!(read_status(&paths, "resumed").unwrap().state, State::Dead);
        assert!(mark_dead(&paths, |_| false, &["resumed".into()]).is_empty(), "resume failure told once");
    }
}

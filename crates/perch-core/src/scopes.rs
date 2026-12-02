//! Ended workers leave nothing running: `run.sh` notes each systemd scope it starts pi in
//! (`agents/<name>/scopes`, one unit per line), and once the worker is ended (stopped, its pi gone,
//! a grace period over) its scopes are stopped with everything still in them (agent-browser,
//! ssh masters, dbus, test tmux servers). Only units this perch home started are touched, never
//! the boss's, and never a scope that holds a visible browser (it may be on the user's screen).

use crate::fs_util::{is_running, read_text};
use crate::paths::Paths;
use crate::store::read_status;
use perch_types::{State, BOSS};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn grace_ms() -> u64 {
    let s = std::env::var("PERCH_SCOPE_GRACE_S").ok().and_then(|v| v.trim().parse::<u64>().ok());
    s.unwrap_or(60) * 1000
}

/// The cgroup directory our user manager puts `systemd-run --user --scope` units in
/// (`…/user@<uid>.service/app.slice`), from this process's own cgroup, or the standard place
/// when we run outside the user manager (`perch remote sync` over ssh sits in a session scope).
pub fn scope_root() -> Option<PathBuf> {
    let own = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = own.lines().find_map(|l| l.strip_prefix("0::"))?;
    let end = path.find("/user@").and_then(|i| path[i + 1..].find('/').map(|j| i + 1 + j));
    let root = match end {
        Some(end) => Path::new("/sys/fs/cgroup").join(path[..end].trim_start_matches('/')).join("app.slice"),
        None => {
            // SAFETY: getuid has no preconditions.
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice"))
        }
    };
    root.is_dir().then_some(root)
}

fn is_unit_name(u: &str) -> bool {
    u.starts_with("perch-")
        && u.ends_with(".scope")
        && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// A browser's main process without `--headless`: a window someone may be looking at.
pub fn visible_browser(cmdline: &[u8]) -> bool {
    let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).collect();
    let Some(prog) = args.first() else { return false };
    let base = String::from_utf8_lossy(prog.rsplit(|&b| b == b'/').next().unwrap_or(prog)).to_lowercase();
    let browser = ["chrom", "firefox", "thorium", "brave"].iter().any(|b| base.contains(b));
    let flag = |f: &[u8]| args.iter().any(|a| a.starts_with(f));
    browser && !flag(b"--type=") && !flag(b"--headless") && !flag(b"-headless")
}

fn holds_visible_browser(dir: &Path) -> bool {
    let procs = read_text(&dir.join("cgroup.procs")).unwrap_or_default();
    procs.lines().any(|pid| fs::read(format!("/proc/{}/cmdline", pid.trim())).is_ok_and(|c| visible_browser(&c)))
}

/// What happened to one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    pub agent: String,
    pub unit: String,
}

/// When `name` was ended (its status's `updated`), if long enough ago for its scopes to go.
fn ended_for_good(paths: &Paths, name: &str, now: u64) -> Option<u64> {
    read_status(paths, name)
        .filter(|s| s.state == State::Stopped && !is_running(s.pid, s.started) && now.saturating_sub(s.updated) >= grace_ms())
        .map(|s| s.updated)
}

/// When a scope started (epoch ms): `perch-<name>-<secs>-<pid>.scope` as run.sh names it, else
/// the cgroup dir's mtime.
fn scope_started_ms(unit: &str, dir: &Path) -> Option<u64> {
    let mut parts = unit.trim_end_matches(".scope").rsplit('-');
    let (_pid, secs) = (parts.next(), parts.next());
    secs.and_then(|s| s.parse::<u64>().ok()).filter(|&s| s > 0).map(|s| s * 1000).or_else(|| {
        let m = fs::metadata(dir).ok()?.modified().ok()?;
        Some(m.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
    })
}

/// Stop the scopes of ended workers among `names` (`systemctl --user stop --no-block`). `root` is
/// the scope cgroup directory (`scope_root()`, or a test's), `stop` runs the stop and says if it worked.
pub fn stop_ended_scopes_with(
    paths: &Paths,
    names: &[String],
    now: u64,
    root: &Path,
    stop: &mut dyn FnMut(&str) -> bool,
) -> Vec<Stopped> {
    let mut out = Vec::new();
    for name in names.iter().filter(|n| n.as_str() != BOSS) {
        let file = paths.scopes(name);
        let Some(list) = read_text(&file) else { continue };
        let Some(ended) = ended_for_good(paths, name, now) else { continue };
        let mut keep: Vec<&str> = Vec::new();
        for unit in list.lines().map(str::trim).filter(|u| is_unit_name(u)) {
            let dir = root.join(unit);
            if !dir.is_dir() {
                continue; // gone already
            }
            // Started after the end: a resume's new run, whose pi has not written its status yet
            // (25 Nov: resumed 2 min after `end`, its fresh scope was stopped 1 s after it started).
            let newer = scope_started_ms(unit, &dir).is_some_and(|t| t >= ended.saturating_sub(1000));
            if newer || holds_visible_browser(&dir) || !stop(unit) {
                keep.push(unit);
                continue;
            }
            out.push(Stopped { agent: name.clone(), unit: unit.to_string() });
        }
        let _ = if keep.is_empty() { fs::remove_file(&file) } else { fs::write(&file, keep.join("\n") + "\n") };
    }
    out
}

pub fn stop_ended_scopes(paths: &Paths, names: &[String], now: u64) -> Vec<Stopped> {
    let Some(root) = scope_root() else { return Vec::new() };
    stop_ended_scopes_with(paths, names, now, &root, &mut |unit| {
        // SAFETY: getuid has no preconditions.
        let runtime = format!("/run/user/{}", unsafe { libc::getuid() });
        Command::new("systemctl")
            .env("XDG_RUNTIME_DIR", std::env::var("XDG_RUNTIME_DIR").unwrap_or(runtime))
            .args(["--user", "stop", "--no-block", unit])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_util::{now_ms, write_json, write_text};
    use perch_types::{Role, Status};

    fn status(name: &str, state: State, pid: u32, updated: u64) -> Status {
        let mut s: Status = serde_json::from_value(serde_json::json!({
            "name": name, "role": "worker", "state": "idle", "headline": "", "milestones": [],
            "completed": 0, "started": 1, "updated": updated, "heartbeat": updated, "pid": pid
        }))
        .unwrap();
        s.state = state;
        s.role = if name == BOSS { Role::Boss } else { Role::Worker };
        s
    }

    #[test]
    fn visible_browsers_are_main_processes_without_headless() {
        assert!(visible_browser(b"/usr/lib/chromium/chromium\0--user-data-dir=/x\0"));
        assert!(!visible_browser(b"/usr/lib/chromium/chromium\0--headless=new\0"));
        assert!(!visible_browser(b"/usr/lib/chromium/chromium\0--type=renderer\0"));
        assert!(!visible_browser(b"/usr/bin/ssh\0-M\0buildbox\0"));
        assert!(visible_browser(b"firefox\0"));
    }

    #[test]
    fn scope_root_is_app_slice_of_the_user_manager() {
        if let Some(r) = scope_root() {
            assert!(r.ends_with("app.slice") && r.to_string_lossy().contains("/user@"), "{r:?}");
        }
    }

    #[test]
    fn only_ended_workers_after_grace_lose_their_scopes() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("home"));
        let root = tmp.path().join("cg");
        let mut c = Command::new("true").spawn().unwrap();
        let gone = c.id();
        let _ = c.wait();
        let live = std::process::id();
        let now = now_ms();
        let old = now - grace_ms() - 1000;
        let agent = |name: &str, st: Status, units: &[&str]| {
            write_json(&paths.status(name), &st).unwrap();
            write_text(&paths.scopes(name), &(units.join("\n") + "\n")).unwrap();
            for u in units {
                fs::create_dir_all(root.join(u)).unwrap();
                write_text(&root.join(u).join("cgroup.procs"), "").unwrap();
            }
        };
        agent("ended", status("ended", State::Stopped, gone, old), &["perch-ended-1-2.scope", "perch-ended-3-4.scope"]);
        agent("fresh", status("fresh", State::Stopped, gone, now), &["perch-fresh-1-2.scope"]);
        agent("dead", status("dead", State::Dead, gone, old), &["perch-dead-1-2.scope"]);
        let mut running = status("running", State::Stopped, live, old);
        running.started = now; // our own process: started before `now`
        agent("running", running, &["perch-running-1-2.scope"]);
        agent(BOSS, status(BOSS, State::Stopped, gone, old), &["perch-boss-1-2.scope"]);
        // A unit that is gone already, and a junk line, are dropped without a stop.
        write_text(&paths.scopes("ended"), "perch-ended-1-2.scope\nperch-ended-3-4.scope\nperch-ended-9-9.scope\n../x\n").unwrap();
        let names: Vec<String> = ["ended", "fresh", "dead", "running", BOSS].iter().map(|s| s.to_string()).collect();
        let mut asked = Vec::new();
        let got = stop_ended_scopes_with(&paths, &names, now, &root, &mut |u| {
            asked.push(u.to_string());
            true
        });
        assert_eq!(asked, vec!["perch-ended-1-2.scope", "perch-ended-3-4.scope"]);
        assert_eq!(got.len(), 2);
        assert!(!paths.scopes("ended").exists(), "list cleared");
        for n in ["fresh", "dead", "running", BOSS] {
            assert!(paths.scopes(n).exists(), "{n} untouched");
        }
        // Resumed after the end, before the new pi wrote its status: the new run's scope stays,
        // the old one goes.
        let resumed = format!("perch-resumed-{}-7.scope", now / 1000);
        agent("resumed", status("resumed", State::Stopped, gone, old), &["perch-resumed-1-2.scope", &resumed]);
        let mut asked = Vec::new();
        stop_ended_scopes_with(&paths, &["resumed".into()], now, &root, &mut |u| {
            asked.push(u.to_string());
            true
        });
        assert_eq!(asked, vec!["perch-resumed-1-2.scope"]);
        assert_eq!(read_text(&paths.scopes("resumed")).unwrap(), format!("{resumed}\n"));
        // A failed stop is retried next time.
        agent("retry", status("retry", State::Stopped, gone, old), &["perch-retry-1-2.scope"]);
        assert!(stop_ended_scopes_with(&paths, &["retry".into()], now, &root, &mut |_| false).is_empty());
        assert!(read_text(&paths.scopes("retry")).unwrap().contains("perch-retry-1-2.scope"));
    }
}

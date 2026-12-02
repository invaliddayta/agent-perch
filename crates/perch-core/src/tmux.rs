//! tmux helpers. `PERCH_TMUX_SOCKET` selects an isolated tmux server (tests/nodes);
//! unset means the default server the user works in.

use crate::fs_util::now_ms;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxResult {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxSession {
    pub name: String,
    pub command: String,
    pub path: String,
    pub pid: u32,
    pub created: u64,
    pub activity: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneInfo {
    pub pane_id: String,
    pub command: String,
    pub in_mode: bool,
    pub dead: bool,
    pub pid: u32,
}

pub fn tmux_socket() -> Option<String> {
    std::env::var("PERCH_TMUX_SOCKET").ok().filter(|s| !s.is_empty())
}

fn tmux_cmd(mut cmd: Command, args: &[&str]) -> TmuxResult {
    let sock = tmux_socket();
    if let Some(s) = sock {
        cmd.args(["-L", &s]);
    }
    match cmd.args(args).output() {
        Ok(out) => TmuxResult {
            ok: out.status.success(),
            out: String::from_utf8_lossy(&out.stdout).trim().to_string(),
            err: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        },
        Err(e) => TmuxResult { ok: false, out: String::new(), err: e.to_string() },
    }
}

pub fn tmux(args: &[&str]) -> TmuxResult {
    tmux_cmd(Command::new("tmux"), args)
}

/// Start a new tmux session. When no tmux server runs yet on this socket, start it inside
/// its own `perch-tmux-*` systemd user scope so the server and every session in it do not
/// live inside the caller's service cgroup (e.g. `perch-web` or `perch-boss`).
pub fn new_session(args: &[&str]) -> TmuxResult {
    let full: Vec<&str> = ["new-session"].iter().chain(args).copied().collect();
    if !tmux(&["list-sessions", "-F", "#{session_name}"]).ok {
        let uid = unsafe { libc::getuid() };
        let xdg = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{uid}"));
        let unit = format!("perch-tmux-{}", now_ms());
        let mut cmd = Command::new("systemd-run");
        cmd.env("XDG_RUNTIME_DIR", xdg);
        cmd.args(["--user", "--scope", "--quiet", "--collect", "--unit", &unit, "tmux"]);
        let r = tmux_cmd(cmd, &full);
        if r.ok {
            return TmuxResult { err: String::new(), ..r };
        }
        // No systemd user manager (or scope disallowed): fall back to plain tmux.
    }
    tmux(&full)
}

pub fn has_session(name: &str) -> bool {
    tmux(&["has-session", "-t", &format!("={name}")]).ok
}

pub fn kill_session(name: &str) -> TmuxResult {
    tmux(&["kill-session", "-t", &format!("={name}")])
}

/// List sessions on the active tmux server, excluding helper sessions named `__*`.
pub fn sessions() -> Vec<TmuxSession> {
    let r = tmux(&[
        "list-sessions",
        "-F",
        "#{session_name}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_pid}\t#{session_created}\t#{session_activity}\t#{session_group}",
    ]);
    if !r.ok {
        return Vec::new();
    }
    parse_sessions(&r.out)
}

pub fn parse_sessions(output: &str) -> Vec<TmuxSession> {
    output
        .lines()
        .filter(|l| !l.is_empty())
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let name = parts.next().filter(|n| !n.starts_with("__"))?;
            let mut next = || parts.next().unwrap_or("");
            let (command, path) = (next().to_string(), next().to_string());
            let pid = next().parse().unwrap_or(0);
            let created = next().parse::<u64>().unwrap_or(0).saturating_mul(1000);
            let activity = next().parse::<u64>().unwrap_or(0).saturating_mul(1000);
            Some(TmuxSession { name: name.to_string(), command, path, pid, created, activity })
        })
        .collect()
}

/// Capture pane text (optionally joining wrapped lines with `-J` and starting at `-S <start>`).
pub fn capture_pane(target: &str, start_line: Option<i32>, join_wrapped: bool) -> TmuxResult {
    let start = start_line.map(|s| s.to_string());
    let mut args = vec!["capture-pane", "-p"];
    if join_wrapped {
        args.push("-J");
    }
    if let Some(s) = &start {
        args.extend(["-S", s]);
    }
    args.extend(["-t", target]);
    tmux(&args)
}

/// Inspect all panes in a tmux session (`list-panes -s`).
pub fn pane_info(session: &str) -> Result<Vec<PaneInfo>, String> {
    let r = tmux(&[
        "list-panes",
        "-s",
        "-t",
        &format!("={session}"),
        "-F",
        "#{pane_id}\t#{pane_current_command}\t#{pane_in_mode}\t#{pane_dead}\t#{pane_pid}",
    ]);
    match (r.ok, r.err.is_empty()) {
        (true, _) => Ok(parse_pane_info(&r.out)),
        (false, true) => Err("no such session".to_string()),
        (false, false) => Err(r.err),
    }
}

pub fn parse_pane_info(output: &str) -> Vec<PaneInfo> {
    output
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let mut parts = line.split('\t');
            let mut next = || parts.next().unwrap_or("");
            PaneInfo {
                pane_id: next().to_string(),
                command: next().to_string(),
                in_mode: next() == "1",
                dead: next() == "1",
                pid: next().parse().unwrap_or(0),
            }
        })
        .collect()
}

/// List foreground command names of panes in the active window of `session`.
pub fn list_pane_commands(session: &str) -> Option<Vec<String>> {
    let r = tmux(&["list-panes", "-t", &format!("={session}:"), "-F", "#{pane_current_command}"]);
    r.ok.then(|| r.out.lines().map(ToString::to_string).collect())
}

pub fn is_shell_command(cmd: &str) -> bool {
    matches!(cmd, "bash" | "zsh" | "sh" | "fish")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sessions_excludes_helpers() {
        let raw = "boss\tpi\t/home/u\t100\t1700000000\t1700000010\t\n\
                   __perch_view_1\tpi\t/home/u\t101\t1700000001\t1700000011\tboss\n\
                   alpha\tbash\t/tmp\t200\t1700000002\t1700000012\t";
        let got = parse_sessions(raw);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "boss");
        assert_eq!(got[0].created, 1_700_000_000_000);
        assert_eq!(got[1].name, "alpha");
        assert_eq!(got[1].pid, 200);
    }

    #[test]
    fn parse_pane_info_handles_flags() {
        let raw = "%1\tpi\t0\t0\t4321\n%2\tbash\t1\t1\t4322\n";
        let panes = parse_pane_info(raw);
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].pane_id, "%1");
        assert!(!panes[0].in_mode && !panes[0].dead);
        assert!(panes[1].in_mode && panes[1].dead);
    }
}

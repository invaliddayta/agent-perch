//! Safe one-tap adoption of unmanaged `pi` sessions: inspects `/proc` process trees and
//! `pi`'s tmux editor rules before typing `/reload`.

use crate::tmux::{capture_pane, pane_info, tmux};
use std::collections::BTreeMap;
use std::fs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorState {
    Idle,
    Busy,
    Typed,
    Unknown,
}

fn is_full_rule(line: &str) -> bool {
    line.chars().all(|c| c == '─') && line.chars().count() >= 8
}

/// Determine whether a captured `pi` terminal screen has an idle, busy, typed, or unknown editor.
pub fn editor_state(screen: &str) -> EditorState {
    let lines: Vec<&str> = screen.split('\n').map(|l| l.trim_end()).collect();
    let Some(bottom) = lines.iter().rposition(|l| is_full_rule(l)) else {
        return EditorState::Unknown;
    };
    if bottom < 1 {
        return EditorState::Unknown;
    }
    let Some(top) = (0..bottom).rev().find(|&i| lines[i].starts_with('─')) else {
        return EditorState::Unknown;
    };
    if bottom - top > 30 {
        return EditorState::Unknown;
    }
    if !is_full_rule(lines[top]) {
        return EditorState::Busy;
    }
    if lines[top + 1..bottom].iter().any(|l| !l.trim().is_empty()) {
        EditorState::Typed
    } else {
        EditorState::Idle
    }
}

#[derive(Debug, Clone, Default)]
pub struct Procs {
    pub kids: BTreeMap<u32, Vec<u32>>,
    pub comm: BTreeMap<u32, String>,
}

/// Snapshot parent/child links and process names from `/proc`.
pub fn read_procs() -> Procs {
    let mut out = Procs::default();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    let parse = |pid: u32| -> Option<(String, u32)> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (open, close) = (stat.find('(')?, stat.rfind(')')?);
        let comm = stat.get(open + 1..close)?.to_string();
        let ppid = stat.get(close + 2..)?.split(' ').nth(1)?.parse().ok()?;
        Some((comm, ppid))
    };
    for entry in rd.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if let Some((comm, ppid)) = parse(pid) {
            out.comm.insert(pid, comm);
            out.kids.entry(ppid).or_default().push(pid);
        }
    }
    out
}

/// Find the nearest `pi` process running under `root` (up to depth 6 in the process tree).
pub fn pi_under(root: u32, procs: &Procs) -> Option<u32> {
    let mut level = vec![root];
    for _ in 0..6 {
        if let Some(&hit) = level.iter().find(|pid| procs.comm.get(pid).is_some_and(|c| c == "pi")) {
            return Some(hit);
        }
        level = level.iter().filter_map(|pid| procs.kids.get(pid)).flatten().copied().collect();
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptCheck {
    pub ok: bool,
    pub pane: Option<String>,
    pub why: Option<String>,
}

impl AdoptCheck {
    pub fn ok(pane: String) -> Self {
        Self { ok: true, pane: Some(pane), why: None }
    }

    pub fn err(why: impl Into<String>) -> Self {
        Self { ok: false, pane: None, why: Some(why.into()) }
    }
}

pub fn check_pi(session: &str) -> AdoptCheck {
    let Ok(all_panes) = pane_info(session) else {
        return AdoptCheck::err("that tmux session is gone");
    };
    let procs = read_procs();
    let matching: Vec<_> = all_panes
        .into_iter()
        .filter(|p| !p.dead && (p.command == "pi" || pi_under(p.pid, &procs).is_some()))
        .collect();
    let pane = match matching.as_slice() {
        [pane] => pane,
        [] => return AdoptCheck::err("no pi is running in it"),
        _ => return AdoptCheck::err("it runs more than one pi"),
    };
    if pane.in_mode {
        return AdoptCheck::err("its terminal is scrolled back (tmux copy mode); press Esc in it first");
    }
    let screen = capture_pane(&pane.pane_id, None, false);
    if !screen.ok {
        return AdoptCheck::err("could not read its screen");
    }
    match editor_state(&screen.out) {
        EditorState::Idle => AdoptCheck::ok(pane.pane_id.clone()),
        EditorState::Busy => AdoptCheck::err("pi is working; try again when it is idle"),
        EditorState::Typed => AdoptCheck::err("there is unsent text in its editor"),
        EditorState::Unknown => AdoptCheck::err("pi's editor is not showing (a menu or dialog may be open)"),
    }
}

/// Type `/reload` into the `pi` running in `session`, only if it is safe right now.
pub fn reload_pi(session: &str) -> AdoptCheck {
    let c = check_pi(session);
    if let Some(ref pane) = c.pane {
        tmux(&["send-keys", "-t", pane, "-l", "/reload"]);
        tmux(&["send-keys", "-t", pane, "Enter"]);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_state_classifies_all_four_states() {
        let rule = "─".repeat(40);
        let idle = format!("hello world\n{rule}\n\n{rule}\nstatus line");
        assert_eq!(editor_state(&idle), EditorState::Idle);

        let typed = format!("hello\n{rule}\ndraft text here\n{rule}\nstatus");
        assert_eq!(editor_state(&typed), EditorState::Typed);

        let busy = format!("hello\n── ⠇ Working ──────────────────\n\n{rule}\nstatus");
        assert_eq!(editor_state(&busy), EditorState::Busy);

        let unknown = "just a bash prompt $ ";
        assert_eq!(editor_state(unknown), EditorState::Unknown);

        // Tall box > 30 lines is treated as unknown
        let mut tall = format!("{rule}\n");
        for _ in 0..32 {
            tall.push('\n');
        }
        tall.push_str(&rule);
        assert_eq!(editor_state(&tall), EditorState::Unknown);
    }

    #[test]
    fn pi_under_finds_nested_pi_within_depth_limit() {
        let mut procs = Procs::default();
        procs.comm.insert(10, "bash".into());
        procs.comm.insert(20, "systemd-run".into());
        procs.comm.insert(30, "pi".into());
        procs.kids.insert(10, vec![20]);
        procs.kids.insert(20, vec![30]);
        assert_eq!(pi_under(10, &procs), Some(30));
        assert_eq!(pi_under(99, &procs), None);
    }
}

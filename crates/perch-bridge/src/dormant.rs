//! Dormant mode: announces a top-level tmux `pi` session in `present/<pid>.json` and polls
//! `adopt/<pid>.json` to transition into a Perch worker in place without restart.

use perch_core::fs_util::{read_json, write_json};
use perch_core::paths::Paths;
use perch_core::store::{is_valid_name, load_settings, user_name};
use perch_types::*;
use std::fs;

#[derive(Debug, Default)]
pub struct DormantState {
    pub host_pid: u32,
    pub host_ppid: u32,
    pub tmux_session: Option<String>,
    pub active: bool,
    pub started: u64,
    pub last_tick: u64,
    pub ticks: u64,
    pub cwd: String,
    pub session_file: Option<String>,
    pub session_name: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub has_ui: bool,
    pub mode: Option<String>,
}

impl DormantState {
    pub fn new(host_pid: u32, host_ppid: u32, tmux_session: Option<String>) -> Self {
        Self {
            host_pid,
            host_ppid,
            tmux_session,
            ..Default::default()
        }
    }

    pub fn announce(&self, paths: &Paths) {
        if !self.active {
            return;
        }
        let Some(ref tmux) = self.tmux_session else {
            return;
        };
        let me = Presence {
            pid: self.host_pid,
            tmux: Some(tmux.clone()),
            cwd: self.cwd.clone(),
            session_file: self.session_file.clone(),
            session_name: self.session_name.clone(),
            model: self.model.clone(),
            started: self.started,
        };
        let _ = write_json(&paths.presence(self.host_pid), &me);
    }

    pub fn on_session_start(
        &mut self,
        paths: &Paths,
        cwd: String,
        session_file: Option<String>,
        session_name: Option<String>,
        model: Option<String>,
        thinking: Option<String>,
        has_ui: bool,
        mode: Option<String>,
        now: u64,
    ) {
        self.cwd = cwd;
        self.session_file = session_file;
        self.session_name = session_name;
        self.model = model;
        self.thinking = thinking;
        self.has_ui = has_ui;
        self.mode = mode;
        self.started = now;
        self.last_tick = now;
        self.ticks = 0;

        // A pi started by another pi (a subagent) is not offered for adoption.
        let ppid = self.host_ppid;
        let parent_is_pi = ppid != 0
            && fs::read_to_string(format!("/proc/{ppid}/comm")).is_ok_and(|s| s.trim() == "pi");
        if self.tmux_session.is_none() || parent_is_pi {
            self.active = false;
            return;
        }
        self.active = true;
        self.announce(paths);
    }

    pub fn stop(&mut self, paths: &Paths) {
        self.active = false;
        let _ = fs::remove_file(paths.presence(self.host_pid));
    }

    /// Poll every 3s for `adopt/<pid>.json`. Returns `Some(worker_name)` if adoption triggered.
    pub fn tick(&mut self, paths: &Paths, now: u64) -> Option<String> {
        if !self.active || now.saturating_sub(self.last_tick) < 3000 {
            return None;
        }
        self.last_tick = now;
        let adopt_file = paths.adopt(self.host_pid);
        let req = read_json::<AdoptTrigger>(&adopt_file);
        let Some(req) = req else {
            self.ticks += 1;
            if self.ticks.is_multiple_of(20) {
                self.announce(paths);
            }
            return None;
        };
        let _ = fs::remove_file(&adopt_file);
        let name = req.name;
        if !is_valid_name(&name) || name == BOSS {
            return None;
        }
        self.stop(paths);
        Some(name)
    }

    pub fn adopt_prompt(paths: &Paths, name: &str) -> String {
        let u = user_name(&load_settings(paths));
        format!(
            "[boss] {u} has put this session under perch as worker \"{name}\"; your Perch instructions are now in your system prompt. \
             Write a short brief of your current task to {} (goal, where the work lives, what done looks like), \
             then call report with a headline and a milestone plan for where you are now, and carry on with your work.",
            paths.brief(name).display()
        )
    }
}

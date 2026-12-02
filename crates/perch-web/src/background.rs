//! `Status.background`: live background work an
//! agent owns, so a worker whose pi is idle but still waits for children is never shown idle.
//! The counting rules live in `perch_core::background`; this is the per-snapshot scan.

use crate::app::App;
use perch_core::background::Dirs;
use perch_types::{Background, Status};
use std::collections::{HashMap, HashSet};

/// How long one scan is reused. Snapshots are built up to every 700 ms (and per `/api/state`);
/// background work changes on a scale of seconds, and the scan costs a few ms on a busy machine.
/// A cached scan: (when, agent-name key, result).
pub type Scan = (std::time::Instant, String, HashMap<String, Background>);

const REUSE: std::time::Duration = std::time::Duration::from_secs(5);

pub fn scan(app: &App, agents: &[Status]) -> HashMap<String, Background> {
    let key: Vec<String> = agents
        .iter()
        .map(|a| format!("{}:{}", if a.node.is_none() { 'L' } else { 'R' }, a.name))
        .collect();
    let key = key.join("\0");
    let mut last = app.background_cache.lock().unwrap();
    if let Some((at, k, v)) = last.as_ref()
        && *k == key
        && at.elapsed() < REUSE
    {
        return v.clone();
    }
    let v = scan_now(app, agents);
    *last = Some((std::time::Instant::now(), key, v.clone()));
    v
}

fn scan_now(app: &App, agents: &[Status]) -> HashMap<String, Background> {
    let local: Vec<&str> = agents.iter().filter(|a| a.node.is_none()).map(|a| a.name.as_str()).collect();
    let remote: HashSet<&str> = agents.iter().filter(|a| a.node.is_some()).map(|a| a.name.as_str()).collect();
    let dirs = Dirs { subagent_runs: app.cfg.subagent_runs.clone(), job_state: app.cfg.job_state.clone(), job_units: app.cfg.job_units.clone() };
    let mut out = perch_core::background::all(&app.paths, &dirs, &local);
    // Remote-node workers may run jobs on the orchestrator (`ssh <hub> "PERCH_NAME=... job run"`).
    // Only insert an entry for remote workers when they actually own active jobs here.
    if !remote.is_empty() {
        perch_core::background::count_jobs(&dirs.job_state, dirs.job_units.as_deref(), &remote, &mut out);
    }
    out
}

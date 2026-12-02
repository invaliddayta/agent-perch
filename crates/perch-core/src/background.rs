//! Live background work an agent owns: the dashboard's `Status.background` (a worker whose pi is
//! idle but still waits for children is never shown idle) and the worker bridge, which holds back
//! a `stopped` notice to the boss while such work will wake the worker.
//!
//! - async pi-subagents runs: `<runs>/*/status.json` with `state` running/queued, a live `pid`,
//!   and `sessionId` / `sessionRoot` / `sessionDir` under `$PERCH_HOME/agents/<name>/session/`.
//!   A `mode: "workflow"` run is only a container: it counts once while none of its children
//!   (`parentWorkflowRunId`) is counted.
//! - `job run` jobs: `<job-state>/*/meta` (`key=value` lines) with `agent=<name>`; `state`
//!   running/starting counts as a job, `queued` as a queued job, and in both cases only while the
//!   job's systemd unit is active (`<units>/invocation:<unit>`, a dangling symlink, exists) when the
//!   units dir is known. The jobs themselves (name, queued, GPU, since) are listed in `job_list`.
//!
//! One scan per snapshot (256 KiB per file), without dropping active runs or jobs behind
//! accumulated finished directories: active systemd `invocation:` units resolve `job run` jobs in
//! O(active jobs), with an mtime-cached full scan as fallback (and for subagent runs).

use crate::paths::Paths;
use perch_types::{Background, JOB_LIST_MAX, JobRef};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Where background work is recorded.
#[derive(Debug, Clone)]
pub struct Dirs {
    /// `PERCH_SUBAGENT_RUNS` (default `/tmp/pi-subagents-uid-<uid>/async-subagent-runs`).
    pub subagent_runs: PathBuf,
    /// `PERCH_JOB_STATE` (default `${XDG_STATE_HOME:-~/.local/state}/agent-job`).
    pub job_state: PathBuf,
    /// `PERCH_JOB_UNITS` (default `/run/user/<uid>/systemd/units`): `invocation:<unit>` exists
    /// while a `job run` unit is active. `None`: trust the job's `meta` state.
    pub job_units: Option<PathBuf>,
}

impl Dirs {
    pub fn from_env() -> Self {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let uid = unsafe { libc::getuid() };
        let state_home = env("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| crate::paths::user_home().join(".local/state"));
        let units = PathBuf::from(format!("/run/user/{uid}/systemd/units"));
        Self {
            subagent_runs: env("PERCH_SUBAGENT_RUNS").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("/tmp/pi-subagents-uid-{uid}/async-subagent-runs"))),
            job_state: env("PERCH_JOB_STATE").map(PathBuf::from).unwrap_or_else(|| state_home.join("agent-job")),
            job_units: match env("PERCH_JOB_UNITS") {
                Some(p) => Some(PathBuf::from(p)),
                None => units.is_dir().then_some(units),
            },
        }
    }
}

/// An agent's session dir as path prefixes (raw and canonical), for `count_subagents`.
pub fn session_prefixes(paths: &Paths, name: &str) -> Vec<String> {
    let d = paths.session_dir(name);
    let mut prefixes = vec![format!("{}/", d.display())];
    if let Ok(c) = fs::canonicalize(&d) {
        let c = format!("{}/", c.display());
        if !prefixes.contains(&c) {
            prefixes.push(c);
        }
    }
    prefixes
}

/// The background work of one agent on this machine that will wake it when it ends: async
/// subagent runs and `job run` jobs with a finish message.
pub fn waking(paths: &Paths, dirs: &Dirs, name: &str) -> Background {
    let mut out = HashMap::new();
    count_subagents(&dirs.subagent_runs, &[(name.to_string(), session_prefixes(paths, name))], &mut out);
    scan_jobs(&dirs.job_state, dirs.job_units.as_deref(), &[name].into(), true, &mut out);
    out.remove(name).unwrap_or_default()
}

/// Only the waking `job run` jobs of one agent on this machine (used by `jobd` on the host so
/// sandboxed workers can check their own jobs without mounting `agent-job` or systemd units).
pub fn waking_jobs(dirs: &Dirs, name: &str) -> Background {
    let mut out = HashMap::new();
    scan_jobs(&dirs.job_state, dirs.job_units.as_deref(), &[name].into(), true, &mut out);
    out.remove(name).unwrap_or_default()
}

/// All background work of these agents on this machine (every agent gets an entry): the
/// dashboard's `Status.background`, the boss's `workers` table and `peek`.
pub fn all(paths: &Paths, dirs: &Dirs, names: &[&str]) -> HashMap<String, Background> {
    let mut out: HashMap<String, Background> = names.iter().map(|n| (n.to_string(), Background::default())).collect();
    if names.is_empty() {
        return out;
    }
    let sessions: Vec<(String, Vec<String>)> = names.iter().map(|n| (n.to_string(), session_prefixes(paths, n))).collect();
    count_subagents(&dirs.subagent_runs, &sessions, &mut out);
    count_jobs(&dirs.job_state, dirs.job_units.as_deref(), &names.iter().copied().collect(), &mut out);
    out
}

const MAX_FILE: u64 = 256 * 1024;

pub fn read_small(path: &Path) -> Option<String> {
    let f = fs::File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut s = String::new();
    f.take(MAX_FILE).read_to_string(&mut s).ok()?;
    Some(s)
}

pub fn pid_alive(pid: u64) -> bool {
    pid > 0 && pid <= i32::MAX as u64 && Path::new(&format!("/proc/{pid}")).exists()
}

/// Which agent's session dir contains `path` (string prefix on the raw and canonical dirs).
fn owner<'a>(path: &str, dirs: &'a [(String, Vec<String>)]) -> Option<&'a str> {
    dirs.iter()
        .find(|(_, prefixes)| prefixes.iter().any(|p| path.starts_with(p.as_str())))
        .map(|(n, _)| n.as_str())
}

/// A parsed non-terminal async subagent run (`state` running/queued). Terminal/unparseable
/// `status.json` files cache as `None` by `(mtime, mtime_nsec, len)` so historical run dirs only
/// `stat` on subsequent scans while live runs are never dropped.
#[derive(Debug, Clone)]
struct SubagentRun {
    pid: u64,
    session_paths: Vec<String>,
    run_id: Option<String>,
    workflow: bool,
    parent: Option<String>,
}
type SubagentCache = HashMap<PathBuf, ((i64, i64, u64), Option<SubagentRun>)>;

fn subagent_run(path: &Path, cache: &mut SubagentCache) -> Option<SubagentRun> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).ok()?;
    let key = (m.mtime(), m.mtime_nsec(), m.len());
    if let Some((k, v)) = cache.get(path)
        && *k == key
    {
        return v.clone();
    }
    let v = read_small(path)
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|j| {
            let state = j.get("state").and_then(Value::as_str).unwrap_or("");
            if state != "running" && state != "queued" {
                return None;
            }
            let pid = j.get("pid").and_then(Value::as_u64)?;
            let session_paths = ["sessionId", "sessionRoot", "sessionDir", "sessionFile"]
                .iter()
                .filter_map(|k| j.get(*k).and_then(Value::as_str).map(str::to_string))
                .collect();
            Some(SubagentRun {
                pid,
                session_paths,
                run_id: j.get("runId").and_then(Value::as_str).map(str::to_string),
                workflow: j.get("mode").and_then(Value::as_str) == Some("workflow"),
                parent: j.get("parentWorkflowRunId").and_then(Value::as_str).map(str::to_string),
            })
        });
    cache.insert(path.to_path_buf(), (key, v.clone()));
    v
}

pub fn count_subagents(root: &Path, dirs: &[(String, Vec<String>)], out: &mut HashMap<String, Background>) {
    static CACHE: std::sync::Mutex<Option<SubagentCache>> = std::sync::Mutex::new(None);
    let Ok(rd) = fs::read_dir(root) else { return };
    let mut guard = CACHE.lock().unwrap();
    let cache = guard.get_or_insert_with(HashMap::new);
    let mut seen = HashSet::new();
    // (agent, run id, workflow container?, parent workflow id)
    let mut live: Vec<(String, String, bool, Option<String>)> = Vec::new();
    for e in rd.flatten() {
        let path = e.path().join("status.json");
        let run = subagent_run(&path, cache);
        seen.insert(path);
        let Some(r) = run else { continue };
        if !pid_alive(r.pid) {
            continue;
        }
        let Some(agent) = r.session_paths.iter().find_map(|p| owner(p, dirs)) else {
            continue;
        };
        let id = r.run_id.unwrap_or_else(|| e.file_name().to_string_lossy().into_owned());
        live.push((agent.to_string(), id, r.workflow, r.parent));
    }
    cache.retain(|k, _| !k.starts_with(root) || seen.contains(k));
    drop(guard);
    let parents: HashSet<&str> = live.iter().filter(|r| !r.2).filter_map(|r| r.3.as_deref()).collect();
    for (agent, id, workflow, _) in &live {
        if *workflow && parents.contains(id.as_str()) {
            continue;
        }
        out.entry(agent.clone()).or_default().subagents += 1;
    }
}

fn meta_get<'a>(meta: &'a str, key: &str) -> Option<&'a str> {
    meta.lines().find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

/// A job's `meta` as far as we need it. Finished jobs pile up (thousands); their meta files no
/// longer change, so each is parsed once and then only stat'ed.
#[derive(Debug, Clone)]
struct Meta {
    agent: String,
    state: String,
    unit: String,
    notify: bool,
    job: JobRef,
}
type MetaCache = HashMap<std::path::PathBuf, ((i64, i64, u64), Option<Meta>)>;

fn job_meta(path: &Path, cache: &mut MetaCache) -> Option<Meta> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).ok()?;
    let key = (m.mtime(), m.mtime_nsec(), m.len());
    if let Some((k, v)) = cache.get(path)
        && *k == key
    {
        return v.clone();
    }
    let v = read_small(path).and_then(|meta| {
        let get = |k: &str| meta_get(&meta, k).unwrap_or("");
        let secs = |k: &str| get(k).parse::<u64>().ok().filter(|&s| s > 0);
        let state = get("state").to_string();
        let queued = state == "queued";
        Some(Meta {
            agent: meta_get(&meta, "agent")?.to_string(),
            unit: get("unit").to_string(),
            notify: get("notify") != "0",
            job: JobRef {
                name: get("name").to_string(),
                queued,
                gpu: get("gpu") == "1",
                since: (if queued { secs("queued") } else { secs("started").or(secs("queued")) }).unwrap_or(0) * 1000,
            },
            state,
        })
    });
    cache.insert(path.to_path_buf(), (key, v.clone()));
    v
}

/// Active `job run` systemd units in `units`: systemd keeps `invocation:<unit>` (a dangling
/// symlink to the invocation id, returned directly by `read_dir`) while a unit is active.
fn active_job_units(units: &Path) -> Option<HashSet<String>> {
    let rd = fs::read_dir(units).ok()?;
    let mut out = HashSet::new();
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(unit) = name.to_str().and_then(|s| s.strip_prefix("invocation:")) else {
            continue;
        };
        if !unit.contains('/') && unit.ends_with(".service") && (unit.starts_with("job-") || unit.starts_with("agent-job-")) {
            out.insert(unit.to_string());
        }
    }
    Some(out)
}

/// Map a `job run` unit (`job-<dir>.service` or test fixture `agent-job-<dir>.service`) to its
/// state directory basename under `agent-job/`.
fn unit_dir_name(unit: &str) -> Option<&str> {
    let rest = unit.strip_prefix("job-").or_else(|| unit.strip_prefix("agent-job-"))?;
    let dir = rest.strip_suffix(".service")?;
    (!dir.is_empty() && !dir.contains('/')).then_some(dir)
}

fn record_job(m: Meta, names: &HashSet<&str>, waking: bool, out: &mut HashMap<String, Background>, touched: &mut HashSet<String>) {
    if !names.contains(m.agent.as_str()) || (waking && !m.notify) {
        return;
    }
    if !m.job.queued && m.state != "running" && m.state != "starting" {
        return;
    }
    let b = out.entry(m.agent.clone()).or_default();
    if m.job.queued {
        b.queued_jobs += 1;
    } else {
        b.jobs += 1;
    }
    b.job_list.push(m.job);
    touched.insert(m.agent);
}

pub fn count_jobs(root: &Path, units: Option<&Path>, names: &HashSet<&str>, out: &mut HashMap<String, Background>) {
    scan_jobs(root, units, names, false, out)
}

/// `count_jobs`; with `waking` only jobs that send their agent a finish message (not `--no-notify`).
/// Also fills `job_list` (oldest first, at most `JOB_LIST_MAX`).
fn scan_jobs(root: &Path, units: Option<&Path>, names: &HashSet<&str>, waking: bool, out: &mut HashMap<String, Background>) {
    static CACHE: std::sync::Mutex<Option<MetaCache>> = std::sync::Mutex::new(None);
    if names.is_empty() {
        return;
    }
    let mut guard = CACHE.lock().unwrap();
    let cache = guard.get_or_insert_with(HashMap::new);
    let mut seen = HashSet::new();
    let mut touched = HashSet::new();

    if let Some(u) = units {
        let Some(active) = active_job_units(u) else { return };
        if active.is_empty() {
            cache.retain(|k, _| !k.starts_with(root));
            return;
        }
        // Fast path: resolve active systemd units directly to `<root>/<dir>/meta` in O(active jobs)
        // instead of scanning thousands of finished job directories.
        let mut unresolved = HashSet::new();
        for unit in active {
            let mut resolved = false;
            if let Some(dir) = unit_dir_name(&unit) {
                let path = root.join(dir).join("meta");
                if let Some(m) = job_meta(&path, cache)
                    && m.unit == unit
                {
                    seen.insert(path);
                    record_job(m, names, waking, out, &mut touched);
                    resolved = true;
                }
            }
            if !resolved {
                unresolved.insert(unit);
            }
        }
        // Fallback when an active job unit's dir name doesn't match `unit_dir_name` (e.g., escaped
        // unit names or legacy test fixtures): scan all job dirs without truncating.
        if !unresolved.is_empty()
            && let Ok(rd) = fs::read_dir(root)
        {
            for e in rd.flatten() {
                let path = e.path().join("meta");
                if seen.contains(&path) {
                    continue;
                }
                let meta = job_meta(&path, cache);
                seen.insert(path);
                let Some(m) = meta else { continue };
                if unresolved.contains(&m.unit) {
                    record_job(m, names, waking, out, &mut touched);
                }
            }
        }
        cache.retain(|k, _| !k.starts_with(root) || seen.contains(k));
    } else {
        let Ok(rd) = fs::read_dir(root) else { return };
        for e in rd.flatten() {
            let path = e.path().join("meta");
            let meta = job_meta(&path, cache);
            seen.insert(path);
            let Some(m) = meta else { continue };
            record_job(m, names, waking, out, &mut touched);
        }
        cache.retain(|k, _| !k.starts_with(root) || seen.contains(k));
    }

    for a in touched {
        let l = &mut out.get_mut(&a).unwrap().job_list;
        l.sort_by(|x, y| (x.since, &x.name).cmp(&(y.since, &y.name)));
        l.truncate(JOB_LIST_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn counts_live_subagents_by_session_dir() {
        let t = tempfile::tempdir().unwrap();
        let runs = t.path().join("runs");
        let me = std::process::id();
        let sess = "/h/.perch/agents/alpha/session/";
        let other = "/h/.perch/agents/beta/session/";
        // running single run of alpha, alive
        write(&runs.join("r1/status.json"), &format!(r#"{{"runId":"r1","state":"running","mode":"single","pid":{me},"sessionId":"{sess}x.jsonl"}}"#));
        // a workflow container of alpha with one live child: container not counted
        write(&runs.join("w1/status.json"), &format!(r#"{{"runId":"w1","state":"running","mode":"workflow","pid":{me},"sessionRoot":"{sess}x"}}"#));
        write(&runs.join("c1/status.json"), &format!(r#"{{"runId":"c1","state":"running","mode":"single","pid":{me},"parentWorkflowRunId":"w1","sessionDir":"{sess}x/c1"}}"#));
        // a workflow container of beta with no live child: counted once
        write(&runs.join("w2/status.json"), &format!(r#"{{"runId":"w2","state":"queued","mode":"workflow","pid":{me},"sessionId":"{other}y.jsonl"}}"#));
        // finished, dead pid, foreign session: not counted
        write(&runs.join("d1/status.json"), &format!(r#"{{"runId":"d1","state":"complete","pid":{me},"sessionId":"{sess}x.jsonl"}}"#));
        write(&runs.join("d2/status.json"), &format!(r#"{{"runId":"d2","state":"running","pid":999999999,"sessionId":"{sess}x.jsonl"}}"#));
        write(&runs.join("d3/status.json"), &format!(r#"{{"runId":"d3","state":"running","pid":{me},"sessionId":"/elsewhere/x.jsonl"}}"#));
        write(&runs.join("bad/status.json"), "not json");
        let dirs = vec![("alpha".to_string(), vec![sess.to_string()]), ("beta".to_string(), vec![other.to_string()])];
        let mut out = HashMap::new();
        count_subagents(&runs, &dirs, &mut out);
        assert_eq!(out["alpha"].subagents, 2);
        assert_eq!(out["beta"].subagents, 1);
    }

    #[test]
    fn counts_running_and_queued_jobs_with_active_units() {
        let t = tempfile::tempdir().unwrap();
        let jobs = t.path().join("jobs");
        let units = t.path().join("units");
        fs::create_dir_all(&units).unwrap();
        write(&jobs.join("a-1/meta"), "name=1\nagent=alpha\nunit=job-alpha-1.service\ngpu=0\nqueued=100\nstate=running\nstarted=200\n");
        write(&jobs.join("a-2/meta"), "name=2\nagent=alpha\nunit=job-alpha-2.service\ngpu=1\nqueued=50\nstate=queued\n");
        write(&jobs.join("a-3/meta"), "name=3\nagent=alpha\nunit=job-alpha-3.service\nstate=running\n"); // unit gone
        write(&jobs.join("a-4/meta"), "name=4\nagent=alpha\nunit=job-alpha-4.service\nstate=finished\n");
        write(&jobs.join("z-1/meta"), "name=1\nagent=zeta\nunit=job-zeta-1.service\nstate=running\n");
        for u in ["job-alpha-1.service", "job-alpha-2.service", "job-alpha-4.service", "job-zeta-1.service"] {
            // as systemd keeps them: a symlink to the invocation id, dangling
            std::os::unix::fs::symlink("0123456789abcdef0123456789abcdef", units.join(format!("invocation:{u}"))).unwrap();
        }
        let names: HashSet<&str> = ["alpha"].into();
        let mut out = HashMap::new();
        count_jobs(&jobs, Some(&units), &names, &mut out);
        let queued = JobRef { name: "2".into(), queued: true, gpu: true, since: 50_000 };
        let running = JobRef { name: "1".into(), queued: false, gpu: false, since: 200_000 };
        assert_eq!(out["alpha"], Background { subagents: 0, jobs: 1, queued_jobs: 1, job_list: vec![queued, running] });
        assert!(!out.contains_key("zeta"));
        // without a units dir the meta state is trusted
        let mut out = HashMap::new();
        count_jobs(&jobs, None, &names, &mut out);
        assert_eq!(out["alpha"].jobs, 2);
    }

    #[test]
    fn waking_skips_no_notify_jobs_and_other_sessions() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path().join("perch"));
        let dirs = Dirs { subagent_runs: t.path().join("runs"), job_state: t.path().join("jobs"), job_units: None };
        assert_eq!(waking(&paths, &dirs, "alpha"), Background::default());
        write(&dirs.job_state.join("alpha-q/meta"), "name=q\nagent=alpha\nunit=\nnotify=0\nstate=running\n");
        assert_eq!(waking(&paths, &dirs, "alpha").jobs, 0, "a --no-notify job wakes nobody");
        write(&dirs.job_state.join("alpha-n/meta"), "name=n\nagent=alpha\nunit=\nnotify=1\nstate=queued\n");
        assert_eq!(waking(&paths, &dirs, "alpha").queued_jobs, 1);
        let sess = format!("{}/x.jsonl", paths.session_dir("beta").display());
        let me = std::process::id();
        write(&dirs.subagent_runs.join("r/status.json"), &format!(r#"{{"runId":"r","state":"running","pid":{me},"sessionId":"{sess}"}}"#));
        assert_eq!(waking(&paths, &dirs, "alpha").subagents, 0);
        assert_eq!(waking(&paths, &dirs, "beta").subagents, 1);
    }

    #[test]
    fn finds_active_jobs_beyond_1024_finished_dirs() {
        let t = tempfile::tempdir().unwrap();
        let jobs = t.path().join("jobs");
        let units = t.path().join("units");
        fs::create_dir_all(&units).unwrap();
        for i in 0..1250 {
            write(
                &jobs.join(format!("old-{i:04}/meta")),
                &format!("name=old-{i:04}\nagent=alpha\nunit=job-old-{i:04}.service\nstate=finished\n"),
            );
        }
        // Unrelated systemd units must not interfere or trigger false matches.
        for u in ["perch-web.service", "dbus-broker.service", "perch-alpha-1-2.scope"] {
            std::os::unix::fs::symlink("deadbeef", units.join(format!("invocation:{u}"))).unwrap();
        }
        // Active running job (dir matches unit: fast path) + queued GPU job (dir differs from unit: fallback path).
        write(
            &jobs.join("alpha-live-run/meta"),
            "name=live-run\nagent=alpha\nunit=job-alpha-live-run.service\ngpu=0\nqueued=100\nstate=running\nstarted=200\n",
        );
        write(
            &jobs.join("custom-dir-queued/meta"),
            "name=live-gpu\nagent=alpha\nunit=job-alpha-live-gpu.service\ngpu=1\nqueued=50\nstate=queued\n",
        );
        for u in ["job-alpha-live-run.service", "job-alpha-live-gpu.service"] {
            std::os::unix::fs::symlink("0123456789abcdef0123456789abcdef", units.join(format!("invocation:{u}"))).unwrap();
        }

        let names: HashSet<&str> = ["alpha"].into();
        // With job_units: Some(...) (fast path + fallback path)
        let mut out = HashMap::new();
        count_jobs(&jobs, Some(&units), &names, &mut out);
        assert_eq!(out["alpha"].jobs, 1);
        assert_eq!(out["alpha"].queued_jobs, 1);
        assert_eq!(
            out["alpha"].job_list,
            vec![
                JobRef { name: "live-gpu".into(), queued: true, gpu: true, since: 50_000 },
                JobRef { name: "live-run".into(), queued: false, gpu: false, since: 200_000 },
            ]
        );

        // With only the fast-path unit active (no fallback scan needed)
        fs::remove_file(units.join("invocation:job-alpha-live-gpu.service")).unwrap();
        let mut out = HashMap::new();
        count_jobs(&jobs, Some(&units), &names, &mut out);
        assert_eq!(out["alpha"].jobs, 1);
        assert_eq!(out["alpha"].queued_jobs, 0);
        assert_eq!(out["alpha"].job_list, vec![JobRef { name: "live-run".into(), queued: false, gpu: false, since: 200_000 }]);

        // With job_units: None (full scan without truncation)
        let mut out = HashMap::new();
        count_jobs(&jobs, None, &names, &mut out);
        assert_eq!(out["alpha"].jobs, 1);
        assert_eq!(out["alpha"].queued_jobs, 1);
    }

    #[test]
    fn finds_live_subagent_beyond_512_finished_dirs() {
        let t = tempfile::tempdir().unwrap();
        let runs = t.path().join("runs");
        let me = std::process::id();
        let sess = "/h/.perch/agents/alpha/session/";
        for i in 0..650 {
            write(
                &runs.join(format!("done-{i:04}/status.json")),
                &format!(r#"{{"runId":"done-{i:04}","state":"complete","pid":{me},"sessionId":"{sess}x.jsonl"}}"#),
            );
        }
        write(
            &runs.join("zzz-live/status.json"),
            &format!(r#"{{"runId":"zzz-live","state":"running","mode":"single","pid":{me},"sessionId":"{sess}x.jsonl"}}"#),
        );
        let dirs = vec![("alpha".to_string(), vec![sess.to_string()])];
        let mut out = HashMap::new();
        count_subagents(&runs, &dirs, &mut out);
        assert_eq!(out["alpha"].subagents, 1);
        // Repeat scan hits the mtime cache for finished runs and still counts the live run.
        let mut out2 = HashMap::new();
        count_subagents(&runs, &dirs, &mut out2);
        assert_eq!(out2["alpha"].subagents, 1);
        // Updating the live run to terminal invalidates its cached entry.
        write(
            &runs.join("zzz-live/status.json"),
            &format!(r#"{{"runId":"zzz-live","state":"complete","mode":"single","pid":{me},"sessionId":"{sess}x.jsonl"}}"#),
        );
        let mut out3 = HashMap::new();
        count_subagents(&runs, &dirs, &mut out3);
        assert_eq!(out3.get("alpha").map_or(0, |b| b.subagents), 0);
    }
}

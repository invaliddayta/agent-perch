//! The boss's `workers` table names the jobs a worker waits on; the stable prompt copy does not
//! (jobs start and end often, and every change re-sends that section). One test: it sets the
//! process environment that `background::Dirs::from_env` reads.

use perch_bridge::boss::{stable_worker_table, worker_table};
use perch_core::fs_util::now_ms;
use perch_core::paths::Paths;
use std::fs;

#[test]
fn workers_table_names_running_and_queued_jobs() {
    let t = tempfile::tempdir().unwrap();
    let (jobs, units) = (t.path().join("jobs"), t.path().join("units"));
    fs::create_dir_all(&units).unwrap();
    // SAFETY: the only test in this binary, set before anything reads the environment.
    unsafe {
        std::env::set_var("PERCH_JOB_STATE", &jobs);
        std::env::set_var("PERCH_JOB_UNITS", &units);
        std::env::set_var("PERCH_SUBAGENT_RUNS", t.path().join("runs"));
    }
    let paths = Paths::new(t.path().join("home"));
    let (now, me) = (now_ms(), std::process::id());
    for (n, state) in [("alpha", "idle"), ("beta", "working"), ("gamma", "idle")] {
        let s = format!(r#"{{"name":"{n}","role":"worker","state":"{state}","headline":"h","started":{now},"updated":{now},"heartbeat":{now},"pid":{me}}}"#);
        fs::create_dir_all(paths.status(n).parent().unwrap()).unwrap();
        fs::write(paths.status(n), s).unwrap();
    }
    let t0 = now / 1000 - 3 * 3600;
    let job = |dir: &str, meta: String, unit: &str| {
        fs::create_dir_all(jobs.join(dir)).unwrap();
        fs::write(jobs.join(dir).join("meta"), meta).unwrap();
        std::os::unix::fs::symlink("0123456789abcdef0123456789abcdef", units.join(format!("invocation:{unit}"))).unwrap();
    };
    job("alpha-route", format!("name=route\nagent=alpha\nunit=job-alpha-route.service\nstate=running\nqueued={t0}\nstarted={t0}\n"), "job-alpha-route.service");
    job("beta-train", format!("name=train\nagent=beta\nunit=job-beta-train.service\ngpu=1\nstate=queued\nqueued={t0}\n"), "job-beta-train.service");
    let table = worker_table(&paths, false, now);
    let line = |n: &str| table.lines().find(|l| l.starts_with(&format!("- {n}:"))).unwrap().to_string();
    assert!(line("alpha").contains("waiting on job route (running 3h)"), "{table}");
    assert!(line("beta").contains("background: job train (queued (GPU) 3h)"), "{table}");
    assert!(!line("gamma").contains("job"), "{table}");
    assert!(!stable_worker_table(&paths, now).contains("job "), "the prompt copy stays stable");
}

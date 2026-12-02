//! Port of TS `test/seed.ts`: fill a throwaway `PERCH_HOME` with fake workers, questions and
//! chat, to look at the dashboard (or `perch status`) without running agents. The fake
//! "processes" are one `sleep`, so they read as alive. Returns the sleep child: kill it when done.

use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const H: f64 = 3_600_000.0;

fn write(p: &Path, v: &Value) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, v.to_string()).unwrap();
}

fn append(p: &Path, v: &Value) {
    use std::io::Write;
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
        .unwrap();
    writeln!(f, "{v}").unwrap();
}

pub struct Seeded {
    pub sleeper: Child,
    pub workers: Vec<String>,
}

impl Drop for Seeded {
    fn drop(&mut self) {
        let _ = self.sleeper.kill();
        let _ = self.sleeper.wait();
    }
}

/// Runs one tmux command on the test server.
pub type Tmux<'a> = &'a dyn Fn(&[&str]);

pub fn seed(home: &Path, tmux: Option<Tmux>) -> Seeded {
    assert!(home.starts_with("/tmp/"), "seed only into a /tmp directory");
    let sleeper = Command::new("sleep")
        .arg("86400")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = sleeper.id();
    let now = perch_core::fs_util::now_ms() as f64;
    let at = |h: f64| (now + h * H) as u64;
    let base = |name: &str, over: Value| -> Value {
        let mut s = json!({
            "name": name, "role": "worker", "state": "working", "headline": "", "milestones": [], "completed": 0,
            // the sleep "process" started just now (a process younger than its status would be another one)
            "started": now as u64, "updated": now as u64 - 60_000, "heartbeat": now as u64, "pid": pid, "tmux": name,
            "model": "anthropic/claude-sonnet-4-5", "thinking": "high", "cost": 3.2, "tokens": 1_200_000, "context": 41,
            "activity": [2, 3, 5, 8, 6, 7, 9, 8, 6, 4, 2, 1], "activityAt": now as u64, "pending": [],
        });
        for (k, v) in over.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    };
    let zeros = json!([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut workers: Vec<(Value, Vec<(f64, &str)>)> = vec![
        (
            base(
                "paper-figs",
                json!({ "headline": "Redrew 9/14 figures. Figure 6 needs Sam's call on the color scheme.", "milestones": ["inventory", "style", "plots", "diagrams", "captions", "final check"], "completed": 3, "cost": 12.8 }),
            ),
            vec![
                (-12.0, "working"),
                (-9.0, "idle"),
                (-4.0, "working"),
                (-0.4, "working"),
            ],
        ),
        (
            base(
                "api-bench",
                json!({ "headline": "Batch tuning: 4,210 req/s at p99 38 ms (was 3,050, goal ≥4,500)", "milestones": ["baseline", "pooling", "batching", "batch sweep", "verify", "writeup"], "completed": 3, "cost": 9.1, "activity": [6, 7, 9, 9, 8, 9, 10, 9, 10, 9, 10, 10], "tool": { "name": "bash", "since": now as u64 - 25 * 60_000, "detail": "./bench.sh --sweep batch=64..512" } }),
            ),
            vec![(-12.0, "working"), (-10.8, "asking"), (-10.5, "working")],
        ),
        (
            base(
                "scraper",
                json!({ "state": "asking", "headline": "Scraper core done, 12/20 tests passing. Asking boss about storage format.", "milestones": ["schema", "fetch", "parse", "store", "tests"], "completed": 3, "cost": 4.3, "pending": ["qx1"] }),
            ),
            vec![
                (-11.0, "working"),
                (-7.5, "asking"),
                (-7.3, "working"),
                (-0.2, "asking"),
            ],
        ),
        (
            base(
                "pose-eval",
                json!({ "state": "done", "headline": "Pose model eval report written: mAP 0.71 (+0.06 vs baseline)", "milestones": ["data", "train", "eval", "report"], "completed": 4, "cost": 8.7, "updated": at(-5.0), "activity": [8, 9, 9, 7, 5, 3, 0, 0, 0, 0, 0, 0] }),
            ),
            vec![(-12.0, "working"), (-4.8, "done")],
        ),
        (
            base(
                "game-jam",
                json!({ "state": "idle", "headline": "Level 3 boss fight playable. Waiting for next task.", "milestones": ["movement", "levels", "boss fight", "polish"], "completed": 3, "cost": 2.7, "updated": at(-9.0), "activity": zeros }),
            ),
            vec![(-12.0, "working"), (-9.4, "idle")],
        ),
        (
            base(
                "db-migrate",
                json!({ "state": "error", "headline": "Migrating the DB schema", "error": "529 overloaded_error: Overloaded", "cost": 0.4 }),
            ),
            vec![(-1.0, "working"), (-0.1, "error")],
        ),
        // Ended: one recently (Ended), three over a day ago (the archive).
        (
            base(
                "docs-pass",
                json!({ "state": "stopped", "headline": "Done: README and API docs updated, PR #41", "milestones": ["read", "write", "review"], "completed": 3, "updated": at(-3.0), "activity": zeros }),
            ),
            vec![(-6.0, "working"), (-3.0, "stopped")],
        ),
    ];
    for (i, n) in ["ci-cache", "logo-svg", "dep-audit"].iter().enumerate() {
        let i = i as f64;
        workers.push((
            base(n, json!({ "state": "stopped", "headline": format!("Done: {n} finished and closed out"), "milestones": ["a", "b"], "completed": 2, "updated": at(-(30.0 + 20.0 * i)), "activity": zeros })),
            vec![(-40.0 - 20.0 * i, "working"), (-30.0 - 20.0 * i, "stopped")],
        ));
    }
    let agents = home.join("agents");
    let mut names = Vec::new();
    for (s, events) in &workers {
        let name = s["name"].as_str().unwrap();
        names.push(name.to_string());
        write(&agents.join(name).join("status.json"), s);
        fs::write(
            agents.join(name).join("brief.md"),
            format!("# {name}\nfake brief\n"),
        )
        .unwrap();
        for (h, state) in events {
            append(
                &agents.join(name).join("events.jsonl"),
                &json!({ "ts": at(*h), "state": state, "headline": s["headline"] }),
            );
        }
    }
    // Delivery receipts: a message from the boss waiting 12 minutes behind api-bench's long command.
    let late = now as u64 - 12 * 60_000;
    write(
        &agents.join("api-bench/picked/mseed1.json"),
        &json!({ "id": "mseed1", "ts": late, "from": "boss", "kind": "message", "text": "Stop the sweep at batch=256 and write up what you have.", "pickedAt": late + 2000, "pid": pid, "expect": "[boss] Stop the sweep at batch=256 and write up what you have.", "tries": 1 }),
    );
    write(
        &agents.join("boss/status.json"),
        &base(
            "boss",
            json!({ "role": "boss", "state": "idle", "headline": "ready", "cost": 6.1 }),
        ),
    );
    let mut settings = serde_json::to_value(perch_core::store::default_settings()).unwrap();
    settings["userName"] = json!("Sam");
    write(&home.join("settings.json"), &settings);
    write(
        &home.join("questions/pq1.json"),
        &json!({ "id": "pq1", "ts": now as u64 - 120_000, "worker": "paper-figs",
            "question": "Figure 6: keep the journal's grayscale, or use the colorblind-safe palette from figures 1-5?",
            "options": ["Grayscale", "Palette", "Make both"], "context": "Both print fine. I'd use the palette; it matches the other figures." }),
    );
    let lines: Vec<(f64, &str, &str, Option<&str>)> = vec![
        (
            -2.0,
            "boss",
            "Morning. Overnight: api-bench went 3,050 → 4,210 req/s, pose-eval finished its report (mAP 0.71) and paper-figs redrew 9/14 figures.",
            None,
        ),
        (
            -1.9,
            "act",
            "answered api-bench: keep the warm-up protocol identical to the baseline",
            Some("api-bench"),
        ),
        (
            -1.8,
            "act",
            "answered scraper: store raw HTML + parsed rows",
            Some("scraper"),
        ),
        (-1.5, "user", "is api-bench going to make 4500 today?", None),
        (
            -1.49,
            "boss",
            "Probably not from batching alone. The sweep's best is `batch 64` at **4,210**; I'd plan connection reuse after the sweep. Queue it?",
            None,
        ),
        (
            -1.4,
            "user",
            "yes queue it. and give me the state of everything",
            None,
        ),
        (
            -1.39,
            "boss",
            "Queued connection reuse for api-bench. Here's where everything stands:\n\n### Running\n- **api-bench**: batch sweep, 3/6 milestones\n  - best so far `batch 64` → 4,210 req/s\n  - next: verify, then connection reuse\n- **paper-figs**: 9/14 figures redrawn\n  - waiting on you for figure 6\n- **scraper**: 12/20 tests pass\n\n### Done\n1. pose-eval: report written, mAP **0.71** (+0.06)\n2. game-jam: level 3 boss fight playable\n\nTo rerun the sweep by hand:\n\n```sh\ncd ~/src/api && ./bench.sh --batch 64 --runs 5\n```\n\nDetails are in [the bench notes](https://example.com/bench).",
            None,
        ),
        (
            -0.04,
            "boss",
            "paper-figs: Figure 6: keep the journal's grayscale, or use the colorblind-safe palette from figures 1-5?",
            Some("paper-figs"),
        ),
    ];
    for (h, from, text, worker) in lines {
        // TS: ts = now + h (hours not scaled there either); kept as is for parity.
        let mut l = json!({ "ts": (now + h) as u64, "from": from, "text": text });
        if let Some(w) = worker {
            l["worker"] = json!(w);
            if from == "boss" {
                l["ref"] = json!("pq1");
            }
        }
        append(&home.join("chat.jsonl"), &l);
    }
    // Terminals for the fake agents on the test tmux server (never your own).
    if let Some(tmux) = tmux {
        for name in std::iter::once("boss").chain(names.iter().map(String::as_str)) {
            tmux(&["kill-session", "-t", &format!("={name}")]);
            let script = format!(
                "bash --norc -c 'printf \"\\e[1;32m{name}\\e[0m fake terminal\\n\"; for i in $(seq 1 120); do printf \"line %3d  \\e[2m─────────────────────\\e[0m  ⠇ working  ✓ done  → next\\n\" $i; done; exec bash --norc'"
            );
            tmux(&[
                "new-session",
                "-d",
                "-s",
                name,
                "-x",
                "160",
                "-y",
                "45",
                &script,
            ]);
        }
    }
    Seeded {
        sleeper,
        workers: names,
    }
}

//! Port of TS `test/cache-warming.ts` at the protocol boundary: prompt cache settings per role as
//! `perch ext-bridge` tells them to the pi shim. The boss gets the 1 h TTL; a worker leaves
//! warming to pi until it has finished (then "stop"); a session without a role sets nothing.
//! (The TS test loaded the extension into a fake pi; here the shim is a thin adapter and the
//! decision is the bridge's `cacheWarmingReply`, so that is what is checked.)
mod common;

use common::TestEnv;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct Bridge {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<Value>,
}

impl Bridge {
    fn start(env: &TestEnv, init: Value) -> Bridge {
        let mut child = env
            .perch(&["ext-bridge"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&l)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut b = Bridge {
            child,
            stdin,
            lines,
        };
        b.send(init);
        b
    }
    fn send(&mut self, v: Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }
    /// The next line of the given type (others are skipped).
    fn next(&self, ty: &str) -> Value {
        loop {
            let v = self
                .lines
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("no {ty} from ext-bridge"));
            if v["type"] == ty {
                return v;
            }
        }
    }
    fn warming(&mut self, id: &str) -> bool {
        self.send(json!({ "type": "cache_warming_query", "id": id }));
        loop {
            let r = self.next("cacheWarmingReply");
            if r["id"] == id {
                return r["done"].as_bool().unwrap();
            }
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn init(role: Option<&str>, name: Option<&str>, dormant: Option<&str>) -> Value {
    json!({ "type": "init", "pid": std::process::id(), "ppid": 1, "uptimeMs": 1000, "envRole": role, "envName": name, "envDormant": dormant, "columns": 80 })
}

#[test]
fn cache_settings_per_role() {
    let env = TestEnv::new("cache-warming");
    let mut ck = common::Checks::default();

    let boss = Bridge::start(&env, init(Some("boss"), None, None));
    let ready = boss.next("ready");
    ck.ok(
        ready["mode"] == "boss" && ready["cacheRetention"] == "long",
        format!("boss: 1 h cache TTL ({})", ready["cacheRetention"]),
    );
    drop(boss);

    let mut w = Bridge::start(&env, init(Some("worker"), Some("w"), None));
    let ready = w.next("ready");
    ck.ok(
        ready["mode"] == "worker" && ready.get("cacheRetention").is_none(),
        format!(
            "worker: default (5 min) cache TTL ({})",
            ready["cacheRetention"]
        ),
    );
    let status = env.paths().status("w");
    let mut states = Vec::new();
    for (i, state) in ["working", "idle", "asking", "done"].iter().enumerate() {
        let mut s: Value = std::fs::read_to_string(&status)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(json!({ "name": "w", "role": "worker" }));
        s["state"] = json!(state);
        std::fs::write(&status, s.to_string()).unwrap();
        states.push((*state, w.warming(&format!("q{i}"))));
    }
    ck.ok(
        states[..3].iter().all(|(_, done)| !done),
        format!("worker working/idle/asking: no override ({states:?})"),
    );
    ck.ok(states[3].1, "worker done: stop");
    drop(w);

    let mut d = Bridge::start(&env, init(None, None, Some("off")));
    let ready = d.next("ready");
    ck.ok(
        ready.get("cacheRetention").is_none() && !d.warming("qd"),
        format!("session without a role: nothing set, pi decides ({ready})"),
    );
    ck.finish();
}

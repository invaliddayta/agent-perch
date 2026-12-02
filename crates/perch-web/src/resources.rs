//! Shared resources for the dashboard (`web/resources.ts`): `$PERCH_HOME/resources.json` lists
//! `[{ "name", "cmd", "every"? }]`; each command runs on its own timer (never overlapping, 20 s
//! timeout) and its last JSON is cached. The snapshot only reads the cache.

use perch_core::fs_util::now_ms;
use perch_core::paths::Paths;
use perch_types::ResourceView;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Spec {
    pub name: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<f64>,
}

#[derive(Default)]
struct Inner {
    cache: BTreeMap<String, ResourceView>,
    timers: Vec<JoinHandle<()>>,
    key: String,
}

#[derive(Default, Clone)]
pub struct Resources {
    inner: Arc<Mutex<Inner>>,
}

pub fn specs(paths: &Paths) -> Vec<Spec> {
    let Ok(t) = std::fs::read_to_string(paths.resources()) else { return vec![] };
    let Ok(serde_json::Value::Array(v)) = serde_json::from_str::<serde_json::Value>(&t) else { return vec![] };
    v.into_iter()
        .filter_map(|x| {
            let name = x.get("name")?.as_str()?.to_string();
            let cmd = x.get("cmd")?.as_str()?.to_string();
            Some(Spec { name, cmd, every: x.get("every").and_then(|e| e.as_f64()) })
        })
        .collect()
}

async fn sample(res: &Resources, s: &Spec) {
    let tried = now_ms();
    let mut cmd = tokio::process::Command::new("bash");
    let home = std::env::var("HOME").unwrap_or_default();
    let path = std::env::var("PATH").unwrap_or_default();
    cmd.arg("-c")
        .arg(&s.cmd)
        .env("PATH", format!("{home}/.local/bin:{path}"))
        .env("PERCH_NAME", "perch-web")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let result: Result<serde_json::Value, String> = match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
        Err(_) => Err("timed out".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(out)) if !out.status.success() => {
            let err = String::from_utf8_lossy(&out.stderr);
            let last = err.trim().lines().last().unwrap_or("").to_string();
            Err(if last.is_empty() { format!("exit {}", out.status.code().unwrap_or(-1)) } else { last })
        }
        Ok(Ok(out)) => serde_json::from_slice(&out.stdout).map_err(|e| e.to_string()),
    };
    let mut st = res.inner.lock().unwrap();
    let r = st.cache.entry(s.name.clone()).or_insert_with(|| ResourceView { name: s.name.clone(), state: "pending".into(), at: None, why: None, data: None });
    let _ = tried;
    match result {
        Ok(v) => {
            r.data = Some(v);
            r.at = Some(now_ms());
            r.state = "ok".into();
            r.why = None;
        }
        Err(e) => {
            r.state = "offline".into();
            r.why = Some(e.chars().take(160).collect());
        }
    }
}

impl Resources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start (or restart, when resources.json changed) the samplers; called once a minute.
    pub fn start(&self, paths: &Paths) {
        let ss = specs(paths);
        let key = serde_json::to_string(&ss).unwrap_or_default();
        let mut st = self.inner.lock().unwrap();
        if key == st.key {
            return;
        }
        st.key = key;
        for t in st.timers.drain(..) {
            t.abort();
        }
        st.cache.retain(|n, _| ss.iter().any(|s| &s.name == n));
        for s in ss {
            let me = self.clone();
            st.timers.push(tokio::spawn(async move {
                loop {
                    sample(&me, &s).await;
                    tokio::time::sleep(Duration::from_secs_f64(s.every.unwrap_or(30.0).max(10.0))).await;
                }
            }));
        }
    }

    pub fn stop(&self) {
        for t in self.inner.lock().unwrap().timers.drain(..) {
            t.abort();
        }
    }

    pub fn state(&self) -> Vec<ResourceView> {
        self.inner.lock().unwrap().cache.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    // Port of TS `test/resources.ts`: background sampling, cache, offline on failure, reload on a
    // changed resources.json.
    use super::*;
    use std::time::Instant;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sampling_cache_offline_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = Paths::new(root);
        let n = root.join("n");
        std::fs::write(&n, "0").unwrap();
        let bench = format!(
            r#"n=$(cat {0}); echo $((n + 1)) > {0}; echo '{{"live":{{"class":"idle"}},"leases":[{{"id":"L1","state":"held","res":"live:S","holder":"w","since":1}}]}}'"#,
            n.display()
        );
        let cfg = serde_json::json!([
            { "name": "bench", "cmd": bench, "every": 10 },
            { "name": "gone", "cmd": "echo 'bench-ctl: cannot reach root@bench-host' >&2; exit 255" },
        ]);
        std::fs::write(paths.resources(), cfg.to_string()).unwrap();
        let res = Resources::new();
        let t0 = Instant::now();
        res.start(&paths);
        assert!(t0.elapsed() < Duration::from_millis(50), "starting the samplers does not block");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let r: BTreeMap<String, ResourceView> = res.state().into_iter().map(|x| (x.name.clone(), x)).collect();
        let o = &r["bench"];
        assert!(o.state == "ok" && o.data.as_ref().unwrap()["leases"].as_array().unwrap().len() == 1, "bench: ok, JSON cached with its lease");
        assert!(o.at.is_some_and(|at| now_ms() - at < 2000), "bench: sample time set");
        let g = &r["gone"];
        assert!(g.state == "offline" && g.why.as_deref().unwrap_or("").contains("cannot reach"), "unreachable: offline with the reason, not an error");
        let t1 = Instant::now();
        for _ in 0..1000 {
            res.state();
        }
        assert!(t1.elapsed() < Duration::from_millis(50), "reading the state runs no command (1000 reads)");
        assert_eq!(std::fs::read_to_string(&n).unwrap().trim(), "1", "one sample per interval, not per read");
        std::fs::write(paths.resources(), serde_json::json!([{ "name": "bench", "cmd": "exit 1" }]).to_string()).unwrap();
        res.start(&paths);
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let r2 = res.state();
        assert!(
            r2.len() == 1 && r2[0].state == "offline" && r2[0].data.is_some(),
            "changed config: dropped 'gone', bench offline keeps its last values: {r2:?}"
        );
        res.stop();
    }
}

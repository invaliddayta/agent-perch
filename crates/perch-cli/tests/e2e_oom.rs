//! Port of TS `test/e2e-oom.ts` part 1, offline: a worker survives a command that runs out of
//! memory (its pi runs in its own systemd scope with `MemoryMax=1G`, `OOMPolicy=continue`).
//! Parts 2-3 (dead pi marked by `perch web`, boss told, resume) are in `e2e_dead.rs`.
mod common;

use common::TestEnv;
use common::fake_model::{ChatReq, FakeModel, Reply, directives, plan, text_of, tool};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::store::live_status;
use perch_types::{ModelChoice, Role, State};
use serde_json::json;
use std::sync::Arc;

/// After the hog's bash result, report "hog exit <N> adj <M>" as finished.
fn brain(req: &ChatReq) -> Reply {
    let last = req.messages().last().cloned().unwrap_or_default();
    if last["role"] == "tool" {
        let out = text_of(&last["content"]);
        if let Some(rest) = out.split("exit=").nth(1) {
            let code: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            let adj: String = out
                .split("adj=")
                .nth(1)
                .map(|r| r.chars().take_while(|c| c.is_ascii_digit()).collect())
                .unwrap_or_default();
            return tool(
                "report",
                json!({ "headline": format!("hog exit {code} adj {adj}"), "finished": true }),
            );
        }
    }
    plan(req, directives)
}

#[test]
fn oom_kill_of_a_command_leaves_pi_running() {
    let mut env = TestEnv::new("e2e-oom");
    env.set("PERCH_SCOPE_PROPS", "MemoryMax=1G MemorySwapMax=0"); // the 1G limit bites at once instead of swapping
    let model = FakeModel::start(Arc::new(brain));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();
    std::fs::create_dir_all(paths.agent("hog")).unwrap();
    std::fs::write(
        paths.brief("hog"),
        "Perch memory test.\nRUN: echo \"adj=$(cat /proc/self/oom_score_adj)\"; python3 -c 'x = bytearray(2 << 30); x[::4096] = b\"a\" * len(x[::4096])'; echo \"exit=$?\"\n",
    )
    .unwrap();
    let o = LaunchOptions {
        name: "hog".into(),
        role: Role::Worker,
        choice: ModelChoice {
            model: "fake/m".into(),
            thinking: "off".into(),
        },
        start_dir: env.root.to_string_lossy().into_owned(),
        prompt: Some(format!(
            "[boss] Read your brief in {} and start.",
            paths.brief("hog").display()
        )),
        session_file: None,
        identity: None,
        routine: false,
    };
    let r = launch(&paths, &o);
    assert!(r.ok, "launch: {:?}", r.error);
    let pid = env.until("hog up", 60, || {
        live_status(&paths, "hog").map(|s| s.pid).filter(|p| *p > 0)
    });
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
    let unit = cgroup.trim().rsplit('/').next().unwrap_or("").to_string();
    assert!(
        unit.starts_with("perch-hog-") && unit.ends_with(".scope"),
        "pi is not in its own scope: {cgroup}"
    );

    // 1. The command runs out of memory; the kernel kills it, pi carries on.
    let done = env.until("hog done", 120, || {
        live_status(&paths, "hog").filter(|s| s.state == State::Done)
    });
    assert!(
        done.headline.contains("137"),
        "the command was not killed (expected exit 137): {}",
        done.headline
    );
    assert!(done.pid == pid && common::pid_alive(pid), "pi survived");

    // 2. The OOM order that makes this hold under load (boss invariant: pi and its bridge are no
    //    more likely to be killed than under TS): the command raised itself to 1000 via BASH_ENV,
    //    pi and its ext-bridge child stay at the lowest unprivileged value (<= the base value).
    let adj = |p: u32| -> i32 {
        std::fs::read_to_string(format!("/proc/{p}/oom_score_adj"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(i32::MAX)
    };
    let base: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap();
    assert!(done.headline.ends_with("adj 1000"), "command oom_score_adj: {}", done.headline);
    let pi_adj = adj(pid);
    assert!(pi_adj <= base.max(100) && pi_adj < 1000, "pi oom_score_adj {pi_adj} (base {base})");
    let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default();
    let bridge = children
        .split_whitespace()
        .filter_map(|c| c.parse::<u32>().ok())
        .find(|c| {
            std::fs::read_to_string(format!("/proc/{c}/cmdline"))
                .is_ok_and(|cl| cl.contains("ext-bridge"))
        })
        .expect("pi has an ext-bridge child");
    assert!(adj(bridge) <= pi_adj, "bridge oom_score_adj {} > pi {pi_adj}", adj(bridge));
}

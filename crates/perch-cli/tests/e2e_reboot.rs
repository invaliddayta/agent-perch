//! Port of TS `test/e2e-reboot.ts`: a reboot, simulated. Before: a boss and a worker run in a tmux
//! server with its own systemd scope. "Shutdown": the tmux server goes (pis get SIGHUP) and the
//! dashboard stops. "Boot": the dashboard starts (`PERCH_BOOT_TIME` = now) and the boss unit
//! `perch install` writes runs `perch boss --wait-online` as a transient systemd service in a bare
//! boot environment. Then: the boss is back in its old conversation, in a tmux server outside the
//! unit, the worker is dead "restarted", the boss is told, and resume brings the worker back.
//! Dead marking and `/api/resume` live in `perch web`.
mod common;

use common::fake_model::{ChatReq, FakeModel, Reply, directives, plan, text, tool};
use common::{TestEnv, http, http_get, read_jsonl};
use perch_core::launch::{LaunchOptions, launch};
use perch_core::store::{live_status, read_status, send_msg};
use perch_types::{InstallOptions, ModelChoice, MsgKind, Role, State};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

fn brain(req: &ChatReq) -> Reply {
    plan(req, |batch| {
        if batch.contains("Call report with headline 'w1 ready'") {
            return vec![
                tool(
                    "report",
                    json!({ "headline": "w1 ready", "milestones": ["wait"] }),
                ),
                tool("bash", json!({ "command": "sleep 120" })),
            ];
        }
        if batch.contains("Reply with exactly the word: booted") {
            return vec![text("booted")];
        }
        if batch.contains("Just reply OK") {
            return vec![text("OK")];
        }
        directives(batch)
    })
}

fn cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .unwrap_or_default()
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

fn is_tmux_scope(unit: &str) -> bool {
    unit.strip_prefix("perch-tmux-")
        .and_then(|r| r.strip_suffix(".scope"))
        .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
}

struct Unit(String);
impl Drop for Unit {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &self.0])
            .status();
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", &self.0])
            .status();
    }
}

#[test]
fn reboot_brings_the_boss_back() {
    let env = TestEnv::new("e2e-reboot");
    let model = FakeModel::start(Arc::new(brain));
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({ "boss": { "model": "fake/m", "thinking": "off" }, "worker": { "model": "fake/m", "thinking": "off" } }));
    env.apply_to_process();
    let paths = env.paths();
    let choice = ModelChoice {
        model: "fake/m".into(),
        thinking: "off".into(),
    };
    let start_dir = env.root.to_string_lossy().into_owned();
    let tmux_server_pid = || {
        common::out(&env.tmux(&["display-message", "-p", "#{pid}"]))
            .trim()
            .parse::<u32>()
            .unwrap_or(0)
    };

    // Before.
    let o = |name: &str, role: Role, prompt: Option<&str>| LaunchOptions {
        name: name.into(),
        role,
        choice: choice.clone(),
        start_dir: start_dir.clone(),
        prompt: prompt.map(str::to_string),
        session_file: None,
        identity: None,
        routine: false,
    };
    assert!(launch(&paths, &o("boss", Role::Boss, None)).ok);
    assert!(launch(&paths, &o("w1", Role::Worker, Some("[boss] Call report with headline 'w1 ready', then run the shell command `sleep 120`, then end your turn."))).ok);
    let boss0 = env.until("boss up", 60, || {
        live_status(&paths, "boss").filter(|s| s.pid > 0 && s.session_file.is_some())
    });
    send_msg(
        &paths,
        "boss",
        common::msg("user", MsgKind::User, "Just reply OK, nothing else."),
    )
    .unwrap();
    let sf0 = boss0.session_file.clone().unwrap();
    env.until("boss conversation saved", 30, || {
        Path::new(&sf0).exists().then_some(())
    });
    env.until("w1 reported and busy", 60, || {
        (live_status(&paths, "w1").is_some_and(|s| s.headline == "w1 ready")
            && env.pane("w1").contains("sleep 120"))
        .then_some(())
    });
    let scope0 = cgroup_of(tmux_server_pid());
    assert!(
        is_tmux_scope(&scope0),
        "tmux server is in {scope0}, not its own scope"
    );
    let web = env.web();
    let port = web.port().expect("perch web up");

    // Shutdown.
    let w1_pid = read_status(&paths, "w1").unwrap().pid;
    env.tmux(&["kill-server"]);
    env.until("pis gone", 30, || {
        (!common::pid_alive(boss0.pid) && !common::pid_alive(w1_pid)).then_some(())
    });
    drop(web);
    let w1_down = read_status(&paths, "w1").unwrap();
    assert!(
        w1_down.state != State::Stopped && w1_down.signal.as_deref() == Some("SIGHUP"),
        "w1 after SIGHUP: {:?} {:?}",
        w1_down.state,
        w1_down.signal
    );

    // Boot.
    std::thread::sleep(Duration::from_secs(1));
    let boot = perch_core::fs_util::now_ms().to_string();
    let port_s = port.to_string();
    let web = env.web_with(&[("PERCH_PORT", &port_s), ("PERCH_BOOT_TIME", &boot)]);
    assert_eq!(web.port(), Some(port), "the dashboard is back on its port");
    env.until("dashboard up after boot", 20, || {
        http_get(port, "/api/state")
    });
    // The perch-boss unit `perch install` writes, as a transient unit in a boot environment.
    let opts = InstallOptions {
        host: "127.0.0.1".into(),
        port,
        public_url: None,
        stt_model: None,
        hostnames: None,
    };
    let path_env = env.var("PATH").unwrap().to_string();
    let (_, boss_unit) = perch_core::install::unit_files(
        &opts,
        &common::repo_root(),
        Path::new(common::perch_bin()),
        &path_env,
        &env.home,
    );
    let lines: Vec<&str> = boss_unit.lines().collect();
    let all = |key: &str| {
        lines
            .iter()
            .filter_map(|l| l.strip_prefix(&format!("{key}=")))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let mut vars: Vec<String> = [
        "HOME",
        "USER",
        "SHELL",
        "LANG",
        "XDG_RUNTIME_DIR",
        "PI_CODING_AGENT_DIR",
        "PI_OFFLINE",
        "PI_SKIP_VERSION_CHECK",
        "PI_TELEMETRY",
        "PERCH_EXT",
        "PERCH_BIN",
    ]
    .iter()
    .filter_map(|k| env.var(k).map(|v| format!("{k}={v}")))
    .collect();
    vars.push(format!("LOGNAME={}", env.var("USER").unwrap_or("")));
    vars.extend(all("Environment"));
    vars.push(format!("PERCH_TMUX_SOCKET={}", env.socket));
    assert!(
        vars.iter()
            .any(|v| *v == format!("PERCH_HOME={}", env.home.display())),
        "the unit's PERCH_HOME: {vars:?}"
    );
    let unit = Unit(format!(
        "perch-test-boss-{}-{}",
        std::process::id(),
        perch_core::fs_util::now_ms()
    ));
    let wd = all("WorkingDirectory")
        .into_iter()
        .next()
        .unwrap_or_else(|| start_dir.clone());
    let exec = all("ExecStart").into_iter().next().expect("ExecStart");
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--unit",
        &unit.0,
        "--collect",
        "-p",
        "Type=oneshot",
        "-p",
        "RemainAfterExit=yes",
        "-p",
        "KillMode=process",
    ])
    .arg(format!("--working-directory={wd}"))
    .args(["/usr/bin/env", "-i"])
    .args(&vars)
    .args(exec.split(' '));
    let r = cmd.output().unwrap();
    assert!(
        r.status.success(),
        "perch boss as a unit: {}",
        common::err(&r)
    );
    let boss1 = env.until("boss back", 90, || {
        live_status(&paths, "boss").filter(|s| s.pid != boss0.pid && common::pid_alive(s.pid))
    });
    assert_eq!(
        boss1.session_file, boss0.session_file,
        "boss came back in its old conversation"
    );
    let scope1 = cgroup_of(tmux_server_pid());
    assert!(
        is_tmux_scope(&scope1),
        "after boot the tmux server is in {scope1}"
    );
    let environ = std::fs::read(format!("/proc/{}/environ", boss1.pid)).unwrap_or_default();
    let environ = String::from_utf8_lossy(&environ);
    assert!(
        !environ
            .split('\0')
            .any(|e| e.starts_with("WAYLAND_DISPLAY=")
                || e.starts_with("DISPLAY=")
                || e.starts_with("SSH_AUTH_SOCK=")),
        "boot environment"
    );

    let dead = env.until("w1 dead", 20, || {
        read_status(&paths, "w1").filter(|s| s.state == State::Dead)
    });
    assert!(
        dead.error.as_deref().unwrap_or("").contains("restarted"),
        "reason: {:?}",
        dead.error
    );
    env.until("boss told", 20, || {
        read_jsonl(&paths.inbox_log("boss"))
            .into_iter()
            .find(|m| m["from"] == "w1" && m["kind"] == "error")
    });

    let since = perch_core::fs_util::now_ms();
    send_msg(
        &paths,
        "boss",
        common::msg("user", MsgKind::User, "Reply with exactly the word: booted"),
    )
    .unwrap();
    env.until("boss replies after boot", 60, || {
        read_jsonl(&paths.chat()).into_iter().find(|l| {
            l["ts"].as_u64().unwrap_or(0) >= since && l["from"] == "boss" && l["text"] == "booted"
        })
    });

    // Stopping the unit leaves the boss alone.
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &unit.0])
        .status();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        common::pid_alive(boss1.pid),
        "stopping the boss unit killed the boss"
    );

    // Resume the worker (unless the boss already did).
    if read_status(&paths, "w1").is_some_and(|s| s.state == State::Dead) {
        let (_, res) =
            http(port, "POST", "/api/resume", Some(&json!({ "name": "w1" }))).expect("resume");
        assert!(
            res["ok"] == true || res["error"].as_str().unwrap_or("").contains("is running"),
            "resume: {res}"
        );
    }
    env.until("w1 back", 60, || {
        live_status(&paths, "w1").filter(|s| s.state != State::Dead && common::pid_alive(s.pid))
    });
    assert!(paths.run_script("w1").exists(), "run.sh");
}

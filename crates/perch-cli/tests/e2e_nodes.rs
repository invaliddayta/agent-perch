//! Port of TS `test/e2e-nodes.ts`: perch nodes against a fake node, i.e. a user sshd on this
//! machine's loopback (127.0.0.2, a free port) installed by the dashboard's own node.sh, with its own
//! perch home and tmux server, as a runtime systemd user unit with a unique name. A real boss pi and
//! a real worker pi on the scripted fake model (no provider calls).
//!
//! Security (negative): node.sh only over HTTPS and only with the public key; it refuses
//! non-Tailscale listen addresses; another key, a password, a non-allowed source address and a
//! non-Tailscale address are refused; a wrong fingerprint is not pinned; a changed host key makes
//! the boss refuse. Function: spawn on the node, report and ask_boss round trip, a message to a busy
//! worker, a file to the node, terminal and history, node off -> offline + notice -> on -> resync, the
//! queued message lands, pi killed -> dead + notice -> resume.
//!
//! The node home lives under the real `$HOME/.cache` (sshd's StrictModes rejects /tmp paths); it,
//! the unit, its control script and its tmux server are removed on every exit path ([`NodeGuard`]).
//! Deviation from TS: the node's `node/env` also points `HOME` at a directory of the test node, so
//! the node's pi never touches the real `~/.pi`.
//! One test per binary: it sets the process environment.
mod common;

use common::fake_model::{ChatReq, FakeModel, Reply, text, text_of, tool};
use common::ws::{Frame, Ws};
use common::{Checks, TestEnv, http_get, http_raw, msg, read_jsonl};
use perch_core::store::{live_status, mailbox, node_live, read_status, send_msg};
use perch_types::{MsgKind, NodeState, State};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LISTEN: &str = "127.0.0.2";

/// TS's node fake model: looks only at the last message when it is a user message.
/// `RUN: <cmd>` -> bash; `TOOL: <name> <json>` -> that tool; `[<w> asks <qid>]` -> answer
/// forty-two; `Read your brief` -> report; else (and after a tool result) "ok".
fn brain(req: &ChatReq) -> Reply {
    let Some(t) = req.last_user() else {
        return text("ok");
    };
    for line in t.lines() {
        if let Some(i) = line.find("RUN: ") {
            return tool("bash", json!({ "command": &line[i + 5..] }));
        }
    }
    for line in t.lines() {
        if let Some(i) = line.find("TOOL: ")
            && let Some((name, args)) = line[i + 6..].split_once(' ')
            && let Ok(v) = serde_json::from_str::<Value>(args.trim())
        {
            return tool(name, v);
        }
    }
    if let Some(i) = t.find(" asks q") {
        let w = t[..i].rsplit('[').next().unwrap_or("");
        let q: String = t[i + 6..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        if !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return tool("answer", json!({ "name": w, "question_id": q, "answer": "forty-two" }));
        }
    }
    if t.contains("Read your brief") {
        return tool(
            "report",
            json!({ "headline": "node worker up", "milestones": ["one", "two", "three"] }),
        );
    }
    text("ok")
}

fn sh(cmd: &str, args: &[&str], env: &[(String, String)], input: Option<&str>) -> Output {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut ch = c.spawn().unwrap_or_else(|e| panic!("{cmd}: {e}"));
    let mut stdin = ch.stdin.take().unwrap();
    if let Some(i) = input {
        let _ = stdin.write_all(i.as_bytes());
    }
    drop(stdin);
    ch.wait_with_output().unwrap()
}

/// A JSON number as f64 (serde_json keeps 64 and 64.0 apart; JS does not). NaN when absent.
fn n(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

fn o(r: &Output) -> String {
    String::from_utf8_lossy(&r.stdout).into_owned()
}
fn e(r: &Output) -> String {
    String::from_utf8_lossy(&r.stderr).into_owned()
}
fn last_line(s: &str) -> &str {
    s.trim().lines().last().unwrap_or("")
}

/// Removes the fake node on every exit path (also on a panic): its ssh master, the runtime unit,
/// its control script, its tmux server, its home.
struct NodeGuard {
    unit: String,
    unit_dir: PathBuf,
    node_root: PathBuf,
    node_tmux: String,
    env: Vec<(String, String)>,
    home: PathBuf,
}

impl Drop for NodeGuard {
    fn drop(&mut self) {
        let paths = perch_core::Paths::new(&self.home);
        if let Some(n) = perch_core::node::get_node(&paths, "fake") {
            let mut a = perch_core::node::ssh_opts(&paths, &n);
            a.extend(["-O".into(), "exit".into(), n.target.clone()]);
            let a: Vec<&str> = a.iter().map(String::as_str).collect();
            let _ = sh("ssh", &a, &self.env, None);
        }
        let svc = format!("{}.service", self.unit);
        let _ = sh("systemctl", &["--user", "disable", "--runtime", "--now", &svc], &self.env, None);
        let _ = std::fs::remove_file(self.unit_dir.join(&svc));
        let _ = sh("systemctl", &["--user", "daemon-reload"], &self.env, None);
        let _ = sh("systemctl", &["--user", "reset-failed", &svc], &self.env, None);
        let _ = sh("tmux", &["-L", &self.node_tmux, "kill-server"], &self.env, None);
        let _ = std::fs::remove_file(common::tmux_socket_path(&self.node_tmux));
        std::thread::sleep(Duration::from_secs(2)); // the pis write their last status as they go
        let _ = std::fs::remove_dir_all(&self.node_root);
    }
}

#[test]
fn nodes_end_to_end() {
    let mut env = TestEnv::new("e2e-nodes");
    let pid = std::process::id();
    let real_home = PathBuf::from(std::env::var("HOME").expect("HOME"));
    let tag = format!("{pid}-{}", env.socket.rsplit('-').next().unwrap_or("0"));
    let node_root = real_home.join(".cache").join(format!("perch-test-node-{tag}"));
    let node_home = node_root.join("home");
    let node_tmux = format!("perch-test-node-{tag}");
    let unit = format!("perch-node-test-{tag}");
    let xdg = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc_getuid() }));
    let unit_dir = PathBuf::from(&xdg).join("systemd/user");
    let me = o(&Command::new("id").arg("-un").output().unwrap()).trim().to_string();

    let model = FakeModel::start(Arc::new(brain));
    model.write_pi_config(&env.pi_dir);
    let mut pi_settings: Value =
        serde_json::from_str(&std::fs::read_to_string(env.pi_dir.join("settings.json")).unwrap())
            .unwrap();
    pi_settings["compaction"] =
        json!({ "reserveTokens": 50000, "modelOverrides": { "fake/m": { "reserveTokens": 70000 } } });
    std::fs::write(env.pi_dir.join("settings.json"), pi_settings.to_string()).unwrap();
    env.fake_settings(json!({ "userName": "Tester" }));
    env.set("PERCH_NODE_FROM", "127.0.0.1");
    env.apply_to_process();
    let paths = env.paths();
    std::fs::create_dir_all(&node_root).unwrap();
    let _guard = NodeGuard {
        unit: unit.clone(),
        unit_dir: unit_dir.clone(),
        node_root: node_root.clone(),
        node_tmux: node_tmux.clone(),
        env: env.vars.clone(),
        home: env.home.clone(),
    };
    let mut c = Checks::default();
    let node_port = common::free_port();
    let mut node_env = env.vars.clone();
    node_env.extend(
        [
            ("PERCH_NODE_HOME", node_home.to_string_lossy().into_owned()),
            ("PERCH_NODE_PORT", node_port.to_string()),
            ("PERCH_NODE_LISTEN", LISTEN.into()),
            ("PERCH_NODE_UNIT", unit.clone()),
            ("PERCH_NODE_BIN", node_root.join("bin").to_string_lossy().into_owned()),
            ("PERCH_NODE_UNIT_DIR", unit_dir.to_string_lossy().into_owned()),
            ("PERCH_NODE_TMUX", node_tmux.clone()),
        ]
        .map(|(k, v)| (k.to_string(), v)),
    );
    let with = |base: &[(String, String)], k: &str, v: &str| {
        let mut x: Vec<(String, String)> = base.iter().filter(|(n, _)| n != k).cloned().collect();
        x.push((k.into(), v.into()));
        x
    };
    let node_sh = node_root.join("node.sh");
    let node_sh_s = node_sh.to_string_lossy().into_owned();
    let ctl = |a: &str| sh(node_root.join("bin").join(&unit).to_str().unwrap(), &[a], &env.vars, None);
    let perch = |a: &[&str]| env.run(a);
    let user_texts = |file: Option<String>| common::session_user_texts(file.as_deref());
    let tool_results = |file: Option<String>| -> Vec<String> {
        let Some(f) = file else { return Vec::new() };
        read_jsonl(Path::new(&f))
            .iter()
            .filter(|x| x["type"] == "message" && x["message"]["role"] == "toolResult")
            .map(|x| text_of(&x["message"]["content"]))
            .collect()
    };
    let boss_file = || read_status(&paths, "boss").and_then(|s| s.session_file);
    let nw_file = || live_status(&paths, "nw").and_then(|s| s.session_file);
    let tell_boss = |t: &str| send_msg(&paths, "boss", msg("user", MsgKind::User, t)).unwrap();
    let tell_nw = |t: &str| send_msg(&paths, "nw", msg("boss", MsgKind::Message, t)).unwrap();
    let table = || perch_bridge::boss::worker_table(&paths, false, perch_core::fs_util::now_ms());

    // ------------------------------------------------ dashboard, node.sh
    let web = env.web_with(&[("PERCH_PUBLIC_URL", "https://perch.test.example/"), ("PERCH_NODE_FROM", "127.0.0.1")]);
    let port = web.port().unwrap_or_else(|| panic!("perch web: {}", web.log()));
    let base = format!("http://127.0.0.1:{port}");
    let state = || http_get(port, "/api/state").unwrap_or(Value::Null);
    let device = |st: &Value| {
        st["devices"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["name"] == "fake").cloned())
            .unwrap_or(Value::Null)
    };
    let (plain, _, _) = http_raw(port, "GET", "/node.sh", &[], b"").unwrap();
    c.ok(plain == 403, format!("node.sh refused over plain http ({plain})"));
    let (code, _, script) =
        http_raw(port, "GET", "/node.sh", &[("host", "perch.test.example")], b"").unwrap();
    let script = String::from_utf8_lossy(&script).into_owned();
    let key_file = perch_core::node::key_file(&paths);
    let pub_key = std::fs::read_to_string(format!("{}.pub", key_file.display())).unwrap_or_default();
    let priv_line = std::fs::read_to_string(&key_file)
        .unwrap_or_default()
        .lines()
        .nth(1)
        .unwrap_or("-")
        .to_string();
    c.ok(
        code == 200
            && !pub_key.trim().is_empty()
            && script.contains(pub_key.trim())
            && !script.contains("PRIVATE KEY")
            && !script.contains(&priv_line),
        format!("node.sh served over the HTTPS address, with the public key only ({code})"),
    );
    c.ok(
        std::fs::metadata(&key_file).ok().map(|m| m.permissions().mode() & 0o777) == Some(0o600),
        "node key is 0600",
    );
    std::fs::write(&node_sh, &script).unwrap();

    for bad in ["0.0.0.0", "192.168.1.5"] {
        let r = sh("bash", &[&node_sh_s], &with(&node_env, "PERCH_NODE_LISTEN", bad), None);
        c.ok(
            !r.status.success() && e(&r).contains("not a Tailscale address"),
            format!("node.sh refuses to listen on {bad}"),
        );
    }
    let inst = sh("bash", &[&node_sh_s], &node_env, None);
    assert!(inst.status.success(), "node.sh: {}\n{}", e(&inst), o(&inst));
    let inst_out = o(&inst);
    let fp = inst_out
        .split("host key: ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .filter(|f| f.starts_with("SHA256:"))
        .unwrap_or("")
        .to_string();
    let add_line = inst_out.lines().find(|l| l.contains("perch node add ")).unwrap_or("");
    c.ok(
        !fp.is_empty() && add_line.contains(&format!("--fingerprint {fp}")),
        format!("node.sh prints the fingerprint and the add line ({fp})"),
    );
    // The test node's pi uses the fake model and no memory, and gets a fake /sys: a discharging
    // battery, a system power sensor and an Apple AGX GPU.
    let fake_sys = node_root.join("sys");
    let sys_file = |f: &str, v: &str| {
        let p = fake_sys.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!("{v}\n")).unwrap();
    };
    for (f, v) in [("type", "Battery"), ("status", "Discharging"), ("capacity", "64"), ("power_now", "-9500000"), ("energy_now", "28500000"), ("energy_full", "44000000")] {
        sys_file(&format!("class/power_supply/BAT0/{f}"), v);
    }
    for (f, v) in [("type", "Mains"), ("online", "0")] {
        sys_file(&format!("class/power_supply/AC/{f}"), v);
    }
    for (f, v) in [("name", "macsmc_hwmon"), ("power1_input", "7250000"), ("power1_label", "Total System Power"), ("temp1_input", "41000"), ("temp1_label", "Heatpipe")] {
        sys_file(&format!("class/hwmon/hwmon0/{f}"), v);
    }
    let agx = |busy: u64| {
        sys_file(
            "class/drm/card0/device/agx_stats",
            &format!("busy_ns {busy}\njobs 7\npstate 1\npower_mw 152\nutil1 1"),
        )
    };
    agx(5_000_000_000_000);
    sys_file("class/drm/card0/device/gpu_memory", "user_committed 568999936\nuser_resident 568999936\nkernel_resident 53149696\nlimit 16692974059\nclient_limit 12457443328\nrefused 0");
    let node_user = node_root.join("user");
    std::fs::create_dir_all(&node_user).unwrap();
    let env_file = node_home.join("node/env");
    let mut ne = std::fs::read_to_string(&env_file).unwrap();
    for (k, v) in [
        ("PI_CODING_AGENT_DIR", env.pi_dir.to_string_lossy().into_owned()),
        ("PI_OFFLINE", "1".into()),
        ("PI_SKIP_VERSION_CHECK", "1".into()),
        ("PI_TELEMETRY", "0".into()),
        ("PERCH_HW_SYS", fake_sys.to_string_lossy().into_owned()),
        ("HOME", node_user.to_string_lossy().into_owned()),
    ] {
        ne.push_str(&format!("export {k}={}\n", perch_core::node::shell_quote(&v)));
    }
    std::fs::write(&env_file, ne).unwrap();
    let cfg = std::fs::read_to_string(node_home.join("node/sshd_config")).unwrap();
    let has = |l: &str| cfg.lines().any(|x| x == l);
    c.ok(
        cfg.lines().filter(|l| l.starts_with("ListenAddress ")).count() == 1
            && has(&format!("ListenAddress {LISTEN}:{node_port}")),
        "sshd listens on one address only",
    );
    c.ok(
        has("AuthenticationMethods publickey")
            && has("PasswordAuthentication no")
            && has("KbdInteractiveAuthentication no")
            && has("PermitRootLogin no")
            && cfg.contains(&format!("AllowUsers {me}"))
            && cfg.contains(&format!("AuthorizedKeysFile {}/node/authorized_keys", node_home.display())),
        "sshd_config: publickey only, no root, AllowUsers, own authorized_keys",
    );
    c.ok(
        std::fs::read_to_string(node_home.join("node/authorized_keys"))
            .unwrap_or_default()
            .starts_with("from=\"127.0.0.1\",restrict,pty "),
        "authorized_keys: from=, restrict,pty",
    );
    env.until("node sshd", 20, || {
        o(&sh("ssh-keyscan", &["-T", "2", "-p", &node_port.to_string(), LISTEN], &env.vars, None))
            .contains("ssh-ed25519")
            .then_some(())
    });

    // ------------------------------------------------ perch node add: pinning
    let target = format!("{me}@{LISTEN}");
    let np = node_port.to_string();
    let nh = node_home.to_string_lossy().into_owned();
    let wrong = perch(&["node", "add", "fake", &target, "--port", &np, "--home", &nh, "--fingerprint", "SHA256:AAAAnotthekeyAAAA"]);
    c.ok(
        !wrong.status.success()
            && e(&wrong).contains("REFUSED")
            && perch_core::node::get_node(&paths, "fake").is_none(),
        "node add refuses a wrong fingerprint and pins nothing",
    );
    let add = perch(&["node", "add", "fake", &target, "--port", &np, "--home", &nh, "--note", "the fake node", "--fingerprint", &fp]);
    c.ok(
        add.status.success() && o(&add).contains("pinned") && o(&add).contains(" on: "),
        format!(
            "node add pins the host key and finds it on: {} {}",
            o(&add).trim().replace('\n', " | "),
            e(&add).trim()
        ),
    );
    c.ok(
        std::fs::read_to_string(perch_core::node::known_hosts(&paths))
            .unwrap_or_default()
            .starts_with(&format!("{} ssh-ed25519 ", perch_core::node::host_alias("fake"))),
        "known_hosts holds the pinned key under the node's alias",
    );
    let node = perch_core::node::get_node(&paths, "fake").expect("node fake added");

    // ------------------------------------------------ negative: who else can get in
    let ssh_base: Vec<String> = ["-F", "/dev/null", "-p", &np, "-o", "BatchMode=yes", "-o", "ConnectTimeout=3", "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "IdentityAgent=none", "-o", "IdentitiesOnly=yes", "-o", "ControlMaster=no", "-o", "ControlPath=none"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let ssh = |extra: &[&str]| {
        let mut a: Vec<&str> = ssh_base.iter().map(String::as_str).collect();
        a.extend_from_slice(extra);
        sh("ssh", &a, &env.vars, Some(""))
    };
    let other = env.root.join("other");
    sh("ssh-keygen", &["-q", "-t", "ed25519", "-N", "", "-f", other.to_str().unwrap()], &env.vars, None);
    let r = ssh(&["-i", other.to_str().unwrap(), &target, "true"]);
    c.ok(r.status.code() == Some(255) && e(&r).contains("Permission denied"), "another key is refused");
    let r = ssh(&["-o", "PubkeyAuthentication=no", "-o", "PreferredAuthentications=password,keyboard-interactive", &target, "true"]);
    c.ok(
        r.status.code() == Some(255) && e(&r).contains("Permission denied (publickey)"),
        format!("a password login is refused, only publickey offered ({})", last_line(&e(&r))),
    );
    let kf = key_file.to_string_lossy().into_owned();
    let r = ssh(&["-i", &kf, "-b", "127.0.0.5", &target, "true"]);
    c.ok(
        r.status.code() == Some(255) && e(&r).contains("Permission denied"),
        "the node key from a non-allowed source address is refused (from=)",
    );
    let r = ssh(&["-i", &kf, &target, "true"]);
    c.ok(r.status.success(), format!("the node key from the allowed address gets in ({})", last_line(&e(&r))));
    let lan = Command::new("ip").args(["-4", "-o", "addr", "show", "scope", "global"]).output().ok().map(|x| o(&x)).unwrap_or_default();
    let lan = lan
        .lines()
        .filter_map(|l| l.split_whitespace().skip_while(|w| *w != "inet").nth(1))
        .filter_map(|a| a.split('/').next())
        .find(|a| !a.starts_with("100."))
        .map(str::to_string);
    for addr in std::iter::once("127.0.0.1".to_string()).chain(lan) {
        let r = sh("bash", &["-c", &format!("exec 3<>/dev/tcp/{addr}/{node_port}")], &env.vars, None);
        c.ok(!r.status.success(), format!("port {node_port} is not reachable on {addr}"));
    }
    let r = ssh(&["-i", &kf, "-W", &format!("127.0.0.1:{port}"), &target]);
    let lower = e(&r).to_lowercase();
    c.ok(
        !r.status.success() && (lower.contains("prohibited") || lower.contains("refused") || lower.contains("failed")),
        format!("port forwarding is refused ({})", last_line(&e(&r))),
    );

    // ------------------------------------------------ the boss spawns a worker on the node
    let b = perch(&["boss"]);
    assert!(b.status.success(), "{}", e(&b));
    env.until("boss up", 60, || {
        (boss_file().is_some() && live_status(&paths, "boss").is_some_and(|s| s.state == State::Idle))
            .then_some(())
    });
    tell_boss(&format!("TOOL: spawn {}", json!({ "name": "nw", "brief": "A test worker on the fake node.", "node": "fake" })));
    // Before (and between) syncs a node worker must never read as dead: its pid belongs to the node.
    let early = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (early, stop, home) = (early.clone(), stop.clone(), env.home.clone());
        std::thread::spawn(move || {
            let paths = perch_core::Paths::new(&home);
            while !stop.load(Ordering::SeqCst) {
                if let Some(s) = live_status(&paths, "nw") {
                    early.lock().unwrap().push(s.state.as_str().to_string());
                }
                let t = perch_bridge::boss::worker_table(&paths, false, perch_core::fs_util::now_ms());
                if let Some(row) = t.lines().find(|l| l.starts_with("- nw")) {
                    early.lock().unwrap().push(if row.contains(": dead") { "dead(table)" } else { "table ok" }.into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };
    env.until("spawn result", 60, || {
        tool_results(boss_file()).into_iter().find(|t| t.contains("node fake"))
    });
    c.ok(
        tool_results(boss_file()).iter().any(|t| t.contains("Started nw [none] on node fake")),
        format!("spawn on the node: {}", tool_results(boss_file()).last().map(|t| t.chars().take(160).collect::<String>()).unwrap_or_default()),
    );
    let sample = || {
        if let Some(s) = live_status(&paths, "nw") {
            early.lock().unwrap().push(s.state.as_str().to_string());
        }
        if let Some(row) = table().lines().find(|l| l.starts_with("- nw")) {
            early.lock().unwrap().push(if row.contains(": dead") { "dead(table)" } else { "table ok" }.into());
        }
    };
    let up = env.until("node worker reports", 60, || {
        sample();
        live_status(&paths, "nw").filter(|s| s.headline == "node worker up")
    });
    stop.store(true, Ordering::SeqCst);
    sampler.join().unwrap();
    c.ok(
        up.node.as_deref() == Some("fake") && up.tmux.as_deref() == Some("fake:nw") && up.milestones.len() == 3,
        "its report shows here, marked with its node",
    );
    let bs = read_status(&paths, "boss").unwrap();
    let (win, lim, tok) = (bs.ctx_window.unwrap_or(0), bs.ctx_limit.unwrap_or(0), bs.ctx_tokens.unwrap_or(0));
    c.ok(
        win > 0 && lim == win.saturating_sub(70000) && tok > 0 && lim > 0 && bs.context == Some(((tok as f64 / lim as f64) * 100.0).round() as u32),
        format!("the boss's context fill is of where pi compacts, with the model's override ({:?}%, {tok}/{lim}, window {win})", bs.context),
    );
    c.ok(
        read_status(&paths, "nw").and_then(|s| s.ctx_window).unwrap_or(0) > 0,
        "and so does a node worker's",
    );
    let early = early.lock().unwrap().clone();
    let mut seen: Vec<&String> = Vec::new();
    for x in &early {
        if !seen.contains(&x) {
            seen.push(x);
        }
    }
    c.ok(
        !early.is_empty() && !early.iter().any(|x| x.starts_with("dead")),
        format!("never dead from spawn to its first report ({seen:?})"),
    );
    // A pid that does not exist here must not make it look dead: only the node decides.
    let raw: Value = perch_core::fs_util::read_json(&paths.status("nw")).unwrap();
    let mut fake_pid = raw.clone();
    fake_pid["pid"] = json!(999_999);
    std::fs::write(paths.status("nw"), fake_pid.to_string()).unwrap();
    c.ok(
        live_status(&paths, "nw").is_some_and(|s| s.state != State::Dead),
        "a pid that does not exist here does not make a node worker dead",
    );
    std::fs::write(paths.status("nw"), raw.to_string()).unwrap();
    c.ok(
        node_home.join("agents/nw/brief.md").exists()
            && node_home.join("app/pi-ext/perch.ts").exists()
            && node_home.join("app/perch").exists(),
        "brief and perch's code (binary + pi extension) are on the node",
    );
    let st = state();
    let dev = device(&st);
    c.ok(
        st["devices"][0]["local"] == true
            && st["devices"][0]["hw"]["mem"]["total"].as_f64().unwrap_or(0.0) > 0.0
            && dev["state"] == "on"
            && st["workers"].as_array().is_some_and(|w| w.iter().any(|w| w["name"] == "nw" && w["node"] == "fake")),
        "the dashboard shows this machine, the node and the worker's node",
    );
    let hw = &dev["hw"];
    let bat = &hw["bat"];
    c.ok(
        n(&bat["pct"]) == 64.0 && bat["status"] == "discharging" && n(&bat["watts"]) == 9.5 && n(&bat["mins"]) == 180.0 && bat["ac"] == false,
        format!("the node's battery arrives with the sync: {bat}"),
    );
    let g = &hw["gpu"];
    c.ok(
        g["name"] == "Apple GPU" && g["shared"] == true && n(&g["used"]) == 543.0 && n(&g["total"]) == 15920.0 && g["util"].as_f64().is_some_and(|u| u <= 1.0) && g.get("watts").is_none() && g.get("temp").is_none(),
        format!("the node's Apple GPU: memory from gpu_memory, no watts or temperature ({g})"),
    );
    agx(5_000_000_000_000 + 600_000_000_000); // 600 s busy within one sync interval: clamped to 100 %
    env.until("GPU busy from busy_ns", 30, || (n(&device(&state())["hw"]["gpu"]["util"]) == 100.0).then_some(()));
    c.ok(true, "GPU % is the busy_ns delta over the sync interval (100 % after a jump)");
    env.until("GPU idle again", 30, || (n(&device(&state())["hw"]["gpu"]["util"]) == 0.0).then_some(()));
    c.ok(true, "and 0 % while busy_ns stands still");
    let dev = device(&state());
    let hw = &dev["hw"];
    c.ok(
        n(&hw["power"]["watts"]) == 7.3 && n(&dev["watts"]) == 7.3 && n(&hw["temp"]["c"]) == 41.0 && hw["mem"]["total"].as_f64().unwrap_or(0.0) > 0.0 && hw["disk"]["free"].as_f64().unwrap_or(0.0) > 0.0 && hw["uptime"].as_f64().unwrap_or(0.0) > 0.0,
        format!("and its power, temperature, memory, disk, uptime ({} W, {}°C)", hw["power"]["watts"], hw["temp"]["c"]),
    );

    // ------------------------------------------------ ask_boss round trip
    tell_nw(&format!("TOOL: ask_boss {}", json!({ "question": "what is the answer?" })));
    env.until("the boss answers the node worker", 60, || {
        user_texts(nw_file()).into_iter().find(|t| t.starts_with("[boss answers q") && t.contains("forty-two"))
    });
    c.ok(
        user_texts(boss_file()).iter().any(|t| t.starts_with("[nw asks q") && t.contains("] what is the answer?")),
        "the question reached the boss",
    );
    c.ok(true, "the answer landed in the node worker's session (mirrored here)");

    // ------------------------------------------------ a message to a busy worker
    tell_nw("RUN: sleep 8");
    env.until("worker busy in sleep 8", 30, || {
        live_status(&paths, "nw")
            .and_then(|s| s.tool)
            .filter(|t| t.detail.as_deref().unwrap_or("").contains("sleep 8"))
    });
    let busy = tell_nw("while busy");
    std::thread::sleep(Duration::from_secs(3));
    let waiting = mailbox(&paths, "nw");
    c.ok(
        waiting.iter().any(|m| m.id == busy.id),
        format!(
            "while it is busy the message shows as not landed ({})",
            waiting.iter().map(|m| m.state.as_str()).collect::<Vec<_>>().join(",")
        ),
    );
    env.until("busy message landed", 40, || {
        read_jsonl(&paths.inbox_log("nw")).iter().any(|l| l["id"] == busy.id.as_str() && l["state"] == "landed").then_some(())
    });
    c.ok(
        user_texts(nw_file()).iter().filter(|t| t.contains("while busy")).count() == 1,
        "it landed once, after the command",
    );
    // TS checked at once. The node reports a message as taken (and its picked/ mirror goes) in the
    // sync after the one whose inbox.log pull showed it landed, so allow two more sync cycles.
    let t0 = Instant::now();
    let mut left = mailbox(&paths, "nw");
    while !left.is_empty() && t0.elapsed() < Duration::from_secs(6) {
        std::thread::sleep(Duration::from_millis(100));
        left = mailbox(&paths, "nw");
    }
    if !left.is_empty() {
        let ls = |d: PathBuf| std::fs::read_dir(&d).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()).unwrap_or_default();
        eprintln!("DEBUG busy id {}\nlocal inbox {:?}\nlocal picked {:?}\nnode inbox {:?}\nnode picked {:?}\nnode inbox.log:\n{}", busy.id,
            ls(paths.inbox("nw")), ls(paths.picked("nw")), ls(node_home.join("agents/nw/inbox")), ls(node_home.join("agents/nw/picked")),
            std::fs::read_to_string(node_home.join("agents/nw/inbox.log")).unwrap_or_default());
        eprintln!("DEBUG web log:\n{}\nnode live {:?}\nnow {}", web.log(), std::fs::read_to_string(paths.node_live("fake")), perch_core::fs_util::now_ms());
    }
    c.ok(
        left.is_empty(),
        format!(
            "nothing waits any more (after {} ms; {:?})",
            t0.elapsed().as_millis(),
            left.iter().map(|m| (&m.state, &m.text)).collect::<Vec<_>>()
        ),
    );

    // ------------------------------------------------ a file from the boss lands on the node, with the node's path
    let doc = env.root.join("notes für dich.md");
    std::fs::write(&doc, "# hello from here\n").unwrap();
    tell_boss(&format!("TOOL: tell {}", json!({ "name": "nw", "message": "a file for you", "files": [doc] })));
    let got = env.until("file message on the node", 60, || {
        user_texts(nw_file()).into_iter().find(|t| t.contains("a file for you"))
    });
    let fm = got
        .split("[file attached: ")
        .nth(1)
        .and_then(|r| r.strip_suffix("]").or(Some(r)))
        .and_then(|r| r.split_once(" (text/markdown, 18 B)"))
        .map(|(p, _)| p.to_string());
    let nfiles = format!("{}/files/f", node_home.display());
    c.ok(
        fm.as_deref().is_some_and(|p| p.starts_with(&nfiles) && p.ends_with("-notes_für_dich.md")),
        format!("the line carries the node's path ({fm:?})"),
    );
    if let Some(p) = &fm {
        c.ok(std::fs::read_to_string(p).ok().as_deref() == Some("# hello from here\n"), "the file is there with its content");
        let mode = |p: &Path| std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
        c.ok(
            mode(Path::new(p)) == 0o600 && mode(Path::new(p).parent().unwrap()) == 0o700,
            "file 0600, dir 0700 on the node",
        );
    }
    let told = read_jsonl(&paths.chat())
        .into_iter()
        .find(|l| l["text"].as_str().unwrap_or("").starts_with("told nw: a file for you"))
        .unwrap_or(Value::Null);
    c.ok(
        told["files"].as_array().is_some_and(|f| f.len() == 1 && f[0]["name"].as_str().is_some_and(|n| paths.file(n).exists()))
            && told["text"].as_str().unwrap_or("").contains("(+1 file)"),
        format!("the chat links the local copy ({told})"),
    );

    // ------------------------------------------------ direct review feedback to node worker
    let rpng = env.root.join("node-shot.png");
    let png_bytes: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    std::fs::write(&rpng, png_bytes).unwrap();
    let ritem = perch_core::reviews::add_review(&paths, "Node shot", "Check on node", "nw", &[&rpng]).unwrap();
    let rbody = json!({ "id": ritem.id, "index": 0, "text": "Node review verbatim feedback" }).to_string();
    let rcode = http_raw(
        port,
        "POST",
        "/api/reviews/comment",
        &[("origin", &base), ("content-type", "application/json")],
        rbody.as_bytes(),
    )
    .map(|r| r.0)
    .unwrap_or(0);
    c.ok(rcode == 200, format!("review comment for node worker accepted ({rcode})"));
    let expected_remote_img = format!("{}/media/review-{}-0.png", node_home.display(), ritem.id);
    let rgot = env.until("node worker gets direct review feedback", 30, || {
        user_texts(nw_file())
            .into_iter()
            .find(|t| t.contains("Node review verbatim feedback"))
    });
    c.ok(
        rgot.contains(&expected_remote_img) && !rgot.contains("review-feedback"),
        format!("node worker got rewritten remote image path ({rgot})"),
    );
    c.ok(
        std::fs::read(&expected_remote_img).ok().as_deref() == Some(png_bytes),
        "review image synced to node media/",
    );
    let boss_fyi = env.until("boss gets one-line direct review FYI", 15, || {
        user_texts(boss_file())
            .into_iter()
            .find(|t| t.contains("for nw delivered directly:"))
    });
    c.ok(
        boss_fyi.contains("FYI only, no action needed") && !boss_fyi.contains("Please route this media review feedback"),
        format!("boss received passive FYI only ({boss_fyi})"),
    );

    // ------------------------------------------------ terminal and history
    let hist = http_get(port, "/api/history?session=fake%3Anw").unwrap_or(Value::Null);
    c.ok(hist["text"].as_str().is_some_and(|t| !t.is_empty()), "history of the node worker's pane");
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut said: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    match Ws::connect(addr, "/api/term?session=fake%3Anw&cols=100&rows=30", Some(&base)) {
        Err(r) => said.push(r),
        Ok(mut ws) => {
            ws.set_timeout(Duration::from_millis(500));
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end {
                match ws.next() {
                    Some(Frame::Binary(d)) => bytes += d.len(),
                    Some(Frame::Text(t)) => said.push(t),
                    Some(Frame::Close(code)) => {
                        said.push(format!("closed {code}"));
                        break;
                    }
                    None => {}
                }
            }
            ws.close();
        }
    }
    c.ok(bytes > 200, format!("terminal attach over ssh ({bytes} bytes; {})", said.join(" ").chars().take(300).collect::<String>()));
    std::thread::sleep(Duration::from_millis(1500));
    c.ok(
        !o(&sh("tmux", &["-L", &node_tmux, "ls", "-F", "#S"], &env.vars, None)).contains("__perch_view_"),
        "the remote viewer session went with the terminal",
    );

    // ------------------------------------------------ node off -> offline -> on -> resync
    let nw_pid = read_status(&paths, "nw").unwrap().pid;
    let off = ctl("off");
    c.ok(off.status.success(), format!("perch-node off: {}", o(&off).lines().next().unwrap_or("")));
    env.until("worker shows offline", 20, || live_status(&paths, "nw").filter(|s| s.state == State::Offline));
    let why = live_status(&paths, "nw").and_then(|s| s.offline);
    c.ok(why.as_deref() == Some("fake off"), format!("offline because {why:?}"));
    c.ok(
        table().contains("- nw [none] (on fake): offline (fake off)"),
        format!("the boss's worker table shows it offline, not dead:\n{}", table()),
    );
    let off_dev = device(&state());
    c.ok(
        off_dev["state"] == "off"
            && n(&off_dev["hw"]["bat"]["pct"]) == 64.0
            && off_dev["hw"]["at"].as_u64().is_some_and(|at| at < perch_core::fs_util::now_ms() - 1000),
        "an off node keeps its last hardware values, with their time",
    );
    c.ok(common::pid_alive(nw_pid), "its pi keeps running on the node");
    let queued = tell_nw("while off");
    tell_boss(&format!("TOOL: spawn {}", json!({ "name": "nw2", "brief": "should be refused", "node": "fake" })));
    env.until("spawn refused", 40, || tool_results(boss_file()).into_iter().find(|t| t.contains("node fake is off")));
    c.ok(true, "spawn on an off node is refused, naming its state");
    std::fs::write(env.root.join("b.md"), "should be refused\n").unwrap();
    let cli = perch(&["spawn", "nw4", env.root.join("b.md").to_str().unwrap(), "--node", "fake"]);
    c.ok(
        cli.status.code() == Some(1) && e(&cli).contains("node fake is off"),
        format!("perch spawn (CLI) is refused too: {}", e(&cli).trim()),
    );
    env.until("boss told the node is off", 40, || {
        user_texts(boss_file()).into_iter().find(|t| t.starts_with("[perch] Node fake is off"))
    });
    c.ok(true, "the boss got one notice that the node is off");
    std::thread::sleep(Duration::from_millis(2500));
    c.ok(
        mailbox(&paths, "nw").iter().any(|m| m.id == queued.id && m.state == "queued"),
        "a message to it waits here",
    );
    c.ok(ctl("on").status.success(), "perch-node on");
    env.until("queued message landed after on", 40, || {
        read_jsonl(&paths.inbox_log("nw")).iter().any(|l| l["id"] == queued.id.as_str() && l["state"] == "landed").then_some(())
    });
    // Under parallel gate load, inbox.log can sync back before node_live flips out of Offline;
    // poll until live_status catches up instead of asserting in a single shot.
    env.until("worker is back from offline", 30, || {
        live_status(&paths, "nw").filter(|s| s.state != State::Offline)
    });
    c.ok(true, "the worker is back from offline");
    env.until("boss told the node is back", 30, || {
        user_texts(boss_file()).into_iter().find(|t| t.starts_with("[perch] Node fake is back"))
    });
    c.ok(
        user_texts(boss_file()).iter().filter(|t| t.starts_with("[perch] Node fake is off")).count() == 1,
        "exactly one off notice",
    );
    env.until("telemetry has a new sample after the offline gap", 12, || {
        let r = perch(&["telemetry", "fake"]);
        if !r.status.success() {
            return None;
        }
        let rows: Vec<Value> = o(&r).lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let gap = rows.iter().position(|r| r["state"] == "off")?;
        (gap > 0
            && rows[gap].as_object().map(|o| o.len()) == Some(3)
            && rows[gap + 1..].iter().any(|r| r["state"] == "on" && n(&r["power"]["watts"]) == 7.3))
            .then_some(())
    });
    c.ok(true, "the node archive contains real power readings on both sides of a sensor-free offline gap");

    // ------------------------------------------------ pi dies on the node -> dead -> resume
    let pid_now = read_status(&paths, "nw").unwrap().pid;
    unsafe { libc_kill(pid_now as i32, 9) };
    env.until("worker dead", 30, || {
        (live_status(&paths, "nw").is_some_and(|s| s.state == State::Dead)
            && read_status(&paths, "nw").is_some_and(|s| s.state == State::Dead))
            .then_some(())
    });
    env.until("boss told it died", 30, || {
        user_texts(boss_file()).into_iter().find(|t| t.starts_with("[nw failed] Its pi is gone"))
    });
    c.ok(true, "the node marked it dead and the boss was told");
    // TS called launch's resume() in-process. Here the library's node code would take this test
    // executable for perch (current_exe) and copy it to the node, so the boss's resume tool (the
    // `perch ext-bridge` process, i.e. the real perch) does it.
    tell_boss(&format!("TOOL: resume {}", json!({ "name": "nw" })));
    let r = env.until("resume result", 60, || {
        tool_results(boss_file()).into_iter().rev().find(|t| t.starts_with("Resuming nw") || t.contains("resume"))
    });
    c.ok(r.starts_with("Resuming nw in tmux session fake:nw."), format!("resume on the node: {r}"));
    env.until("worker running again", 40, || {
        live_status(&paths, "nw").filter(|s| !matches!(s.state, State::Dead | State::Offline) && s.pid != pid_now && s.pid != nw_pid)
    });
    c.ok(true, "it runs again in its own conversation");

    // ------------------------------------------------ the host key changes: refuse, tell the boss
    let _ = std::fs::remove_file(node_home.join("node/ssh_host_ed25519_key"));
    let _ = std::fs::remove_file(node_home.join("node/ssh_host_ed25519_key.pub"));
    {
        // The open connection would hide it until it drops.
        let mut a = perch_core::node::ssh_opts(&paths, &node);
        a.extend(["-O".into(), "exit".into(), node.target.clone()]);
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        sh("ssh", &a, &env.vars, None);
    }
    let re = sh("bash", &[&node_sh_s], &node_env, None);
    c.ok(re.status.success(), format!("node.sh again: a new host key ({})", last_line(&e(&re))));
    env.until("host key change noticed", 30, || {
        node_live(&paths, "fake").filter(|l| l.state == NodeState::HostKeyChanged)
    });
    env.until("boss told about the host key", 30, || {
        user_texts(boss_file()).into_iter().find(|t| t.starts_with("[perch] Node fake has a different host key"))
    });
    c.ok(true, "the boss got a notice that the host key changed");
    tell_boss(&format!("TOOL: spawn {}", json!({ "name": "nw3", "brief": "should be refused", "node": "fake" })));
    env.until("spawn refused on host key", 40, || {
        tool_results(boss_file()).into_iter().find(|t| t.contains("node fake has a different host key"))
    });
    c.ok(true, "spawn is refused while the host key does not match");
    c.ok(
        live_status(&paths, "nw").is_some_and(|s| s.state == State::Offline),
        "its worker shows offline meanwhile",
    );
    drop(web);
    c.finish();
}

unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

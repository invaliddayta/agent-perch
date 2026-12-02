//! `perch` CLI: flags, texts and exit codes against the TS `bin/perch.ts`, `bin/install.ts`,
//! `bin/telemetry.ts`, `scripts/dictation-corpus.py` and `ext/remote.ts`. Every test has its own
//! temp `PERCH_HOME`/`HOME`/tmux socket and runs the real binary with a cleared environment, so
//! the tests run in parallel and never see the caller's perch.
mod common;

use common::{TestEnv, err, out};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const PNG_1X1: [u8; 70] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 248, 207, 80, 15, 0, 3,
    134, 1, 128, 90, 52, 125, 107, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// A status file for an agent whose "pi" is this test process (alive, started before now).
fn fake_agent(env: &TestEnv, name: &str, state: &str) {
    let dir = env.home.join("agents").join(name);
    fs::create_dir_all(&dir).unwrap();
    let now = perch_core::fs_util::now_ms();
    let s = json!({ "name": name, "role": if name == "boss" { "boss" } else { "worker" }, "state": state, "headline": format!("{name} headline"),
        "milestones": ["a", "b"], "completed": 1, "started": now, "updated": now, "heartbeat": now, "pid": std::process::id(),
        "cost": 0, "tokens": 0, "activity": [], "activityAt": now, "pending": [] });
    fs::write(dir.join("status.json"), s.to_string()).unwrap();
}

/// Shims for the system tools `perch install` calls, so a real install runs without touching
/// the user's systemd: every call is logged to `<root>/calls.log`.
fn shim_system_tools(env: &mut TestEnv) {
    let bin = env.root.join("shims");
    fs::create_dir_all(&bin).unwrap();
    let log = env.root.join("calls.log");
    for tool in ["systemctl", "loginctl", "tailscale"] {
        let code = if tool == "tailscale" { 1 } else { 0 };
        let body = format!(
            "#!/bin/sh\necho \"{tool} $*\" >> '{}'\n[ \"$1 $2 $3\" = 'show-user {} -p' ] && echo yes\nexit {code}\n",
            log.display(),
            env.var("USER").unwrap_or("")
        );
        let p = bin.join(tool);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", bin.display(), env.var("PATH").unwrap());
    env.set("PATH", &path);
}

#[test]
fn version_and_usage() {
    let env = TestEnv::new("usage");
    let o = env.run(&["--version"]);
    assert!(o.status.success());
    let arch = perch_core::node::host_arch();
    assert_eq!(
        out(&o).trim(),
        format!("perch {} {arch}", env!("CARGO_PKG_VERSION"))
    );
    for args in [&[][..], &["nonsense"][..]] {
        let o = env.run(args);
        assert_eq!(o.status.code(), Some(0), "TS prints the usage and exits 0");
        assert!(out(&o).starts_with("usage: perch install | uninstall | boss | status | say <message> | notify <agent> <text> | at <when> <target> <msg> | every <cal> <target> <msg|--spawn brief> | schedule list|rm|run|log | review add|release | web | telemetry <host> [--from UTC] [--to UTC] [--csv] | runscripts | spawn <name> <brief> [--node N] | node add|rm|list|key|ssh\n"));
    }
}

#[test]
fn install_dry_run_into_custom_home() {
    let env = TestEnv::new("install-dry");
    let o = env.run(&[
        "install",
        "--dry-run",
        "--host",
        "127.0.0.1",
        "--port",
        "4400",
        "--hostnames",
        "a.example,b.example",
    ]);
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    let text = out(&o);
    let loader = env.pi_dir.join("extensions/perch.ts");
    let units = env.user_home.join(".config/systemd/user");
    assert!(
        text.starts_with(&format!("# {}\n", loader.display())),
        "{text}"
    );
    assert!(text.contains(&format!(
        "# {}\n",
        units.join("perch-web.service").display()
    )));
    assert!(text.contains(&format!(
        "# {}\n",
        units.join("perch-boss.service").display()
    )));
    let (web, boss) = text.split_once("perch-boss.service\n").unwrap();
    assert!(
        web.contains("UMask=0077")
            && web.contains("KillMode=process")
            && web.contains("Restart=always")
    );
    assert!(web.contains(&format!("ExecStart={} web", common::perch_bin())));
    assert!(web.contains(&format!("Environment=PERCH_HOME={}", env.home.display())));
    assert!(
        web.contains("Environment=PERCH_PORT=4400")
            && web.contains("Environment=PERCH_HOSTNAMES=a.example,b.example")
    );
    assert!(
        !boss.contains("UMask")
            && boss.contains("KillMode=process")
            && boss.contains("Type=oneshot")
    );
    assert!(boss.contains(&format!(
        "ExecStart={} boss --wait-online",
        common::perch_bin()
    )));
    assert!(text.contains("process.env.PERCH_EXT") && text.contains("pi-ext/perch.ts"));
    // A dry run writes nothing.
    assert!(!loader.exists() && !units.exists() && !env.home.join("install.json").exists());
}

#[test]
fn install_refusals_and_flag_errors() {
    let env = TestEnv::new("install-refuse");
    for host in ["0.0.0.0", "::", "[::]", "*"] {
        let o = env.run(&["install", "--dry-run", "--host", host]);
        assert_eq!(o.status.code(), Some(1));
        assert!(err(&o).contains(
            "✗ perch has no login: anyone who reaches the dashboard can type into your terminals."
        ));
    }
    let o = env.run(&["install", "--bogus"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).starts_with("unknown option --bogus\nusage: perch install [--host ADDRESS]"));
    let o = env.run(&["install", "--host"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).starts_with("--host needs a value\n"));
    let o = env.run(&["install", "--dry-run", "--port", "0"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("✗ --port: 0 is not a port"));
}

#[test]
fn install_persists_options_and_uninstall_removes_units() {
    let mut env = TestEnv::new("install-real");
    shim_system_tools(&mut env);
    let o = env.run(&[
        "install",
        "--no-start",
        "--host",
        "127.0.0.1",
        "--port",
        "4401",
        "--public-url",
        "https://box.example/",
    ]);
    assert_eq!(o.status.code(), Some(0), "{}{}", out(&o), err(&o));
    let saved: Value =
        serde_json::from_str(&fs::read_to_string(env.home.join("install.json")).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({ "host": "127.0.0.1", "port": 4401, "publicUrl": "https://box.example/" })
    );
    let units = env.user_home.join(".config/systemd/user");
    assert!(
        units.join("perch-web.service").is_file() && units.join("perch-boss.service").is_file()
    );
    assert!(env.pi_dir.join("extensions/perch.ts").is_file());
    let calls = fs::read_to_string(env.root.join("calls.log")).unwrap();
    assert!(
        calls.contains("systemctl --user daemon-reload")
            && calls.contains("systemctl --user enable perch-web.service perch-boss.service")
    );
    assert!(
        !calls.contains("start"),
        "--no-start starts nothing: {calls}"
    );
    assert!(out(&o).contains("perch is installed (not started)."));
    // Again without flags: the saved options are kept; an empty value clears an optional one.
    let o = env.run(&["install", "--no-start", "--public-url", ""]);
    assert_eq!(o.status.code(), Some(0));
    let saved: Value =
        serde_json::from_str(&fs::read_to_string(env.home.join("install.json")).unwrap()).unwrap();
    assert_eq!(saved, json!({ "host": "127.0.0.1", "port": 4401 }));
    let o = env.run(&["uninstall"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(
        !units.join("perch-web.service").exists()
            && !env.pi_dir.join("extensions/perch.ts").exists()
    );
    assert!(out(&o).contains(&format!("Your data stays in {}.", env.home.display())));
    assert!(
        env.home.join("install.json").exists(),
        "uninstall keeps the data"
    );
}

#[test]
fn status_lists_seeded_agents() {
    let env = TestEnv::new("status");
    let seeded = common::seed::seed(&env.home, None);
    let o = env.run(&["status"]);
    assert!(o.status.success());
    let text = out(&o);
    assert!(
        text.contains("paper-figs       working  3/6  Redrew 9/14 figures."),
        "{text}"
    );
    assert!(text.contains("scraper          asking   3/5  Scraper core done"));
    assert!(text.contains("docs-pass        stopped  3/3  Done: README"));
    assert!(text.contains(&format!("{:<16} {:<8} 0/0  ready", "boss", "idle")));
    assert_eq!(text.lines().count(), seeded.workers.len() + 1);
    drop(seeded);
    // The sleep is gone: running agents now read as dead.
    let o = env.run(&["status"]);
    assert!(out(&o).contains("paper-figs       dead     3/6"));
}

#[test]
fn say_and_notify() {
    let env = TestEnv::new("say");
    let o = env.run(&["say"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (Some(1), "usage: perch say <message>\n")
    );
    let o = env.run(&["say", "hello", " there "]);
    assert!(o.status.success(), "{}", err(&o));
    let chat = common::read_jsonl(&env.home.join("chat.jsonl"));
    assert_eq!(
        (chat[0]["from"].as_str(), chat[0]["text"].as_str()),
        (Some("user"), Some("hello  there"))
    );
    let inbox: Vec<_> = fs::read_dir(env.home.join("agents/boss/inbox"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(inbox.len(), 1);
    let m: Value = serde_json::from_str(&fs::read_to_string(inbox[0].path()).unwrap()).unwrap();
    assert_eq!(
        (m["kind"].as_str(), m["from"].as_str()),
        (Some("user"), Some("user"))
    );

    let o = env.run(&["notify", "nobody", "x"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o),
        "perch notify: no agent named nobody (agents: )\n",
        "the boss has an inbox but no status yet"
    );
    fake_agent(&env, "w", "idle");
    let o = env
        .perch(&["notify", "w", "job", "done:", "exit 0"])
        .env("PERCH_NAME", "w")
        .output()
        .unwrap();
    assert!(o.status.success());
    let id = out(&o).trim().to_string();
    assert!(id.starts_with('m'), "prints the message id: {id}");
    let f = fs::read_dir(env.home.join("agents/w/inbox"))
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .ends_with(&format!("-{id}.json"))
        })
        .unwrap();
    let m: Value = serde_json::from_str(&fs::read_to_string(f.path()).unwrap()).unwrap();
    assert_eq!(
        (m["kind"].as_str(), m["from"].as_str(), m["text"].as_str()),
        (Some("notify"), Some("w"), Some("job done: exit 0"))
    );
    // "-" or no text: stdin; without PERCH_NAME/PERCH_SESSION the sender is "cli".
    let o = env.run_stdin(&["notify", "w", "-"], "  from stdin\n");
    assert!(o.status.success());
    let o = env.run_stdin(&["notify", "w"], "");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o),
        "usage: perch notify <agent> <text>   (text \"-\" or none: read stdin)\n"
    );
    let texts: Vec<Value> = fs::read_dir(env.home.join("agents/w/inbox"))
        .unwrap()
        .flatten()
        .map(|e| serde_json::from_str(&fs::read_to_string(e.path()).unwrap()).unwrap())
        .collect();
    assert!(
        texts
            .iter()
            .any(|m| m["text"] == "from stdin" && m["from"] == "cli")
    );
}

#[test]
fn review_add_and_release() {
    let env = TestEnv::new("review");
    let o = env.run(&["review"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("usage: perch review add [--from worker]"));
    let png = env.root.join("shot.png");
    fs::write(&png, PNG_1X1).unwrap();
    let o = env.run(&[
        "review",
        "add",
        "--from",
        "w1",
        "Title",
        "Look at this",
        png.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), "Queued for Overview → Needs review (1 files).\n");
    assert_eq!(mode(&env.home.join("reviews")), 0o700);
    // Disguised content is refused, nothing leaks the local path.
    let bad = env.root.join("fake.png");
    fs::write(&bad, b"<html>not a png</html>").unwrap();
    let o = env.run(&["review", "add", "T", "R", bad.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        err(&o).starts_with("perch review: ") && !err(&o).contains(env.root.to_str().unwrap()),
        "{}",
        err(&o)
    );
    let o = env.run(&["review", "add", "T", "R"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (Some(1), "perch review: Give 1 to 6 local media files.\n")
    );
    for args in [
        &["review", "release"][..],
        &["review", "release", "x", "0"],
        &["review", "release", "r1abc", "01"],
        &["review", "release", "r1abc", "0", "extra"],
    ] {
        let o = env.run(args);
        assert_eq!(
            (o.status.code(), err(&o).as_str()),
            (
                Some(1),
                "usage: perch review release <review-id> <file-index>\n"
            ),
            "{args:?}"
        );
    }
}

fn telemetry_rows(env: &TestEnv) {
    let dir = env.home.join("telemetry/gs");
    fs::create_dir_all(&dir).unwrap();
    let day1 = "2026-01-01";
    let t0 = 1_767_225_600_000u64; // 2026-01-01T00:00:00Z
    let rows = [
        json!({ "at": t0 + 1000, "host": "gs", "state": "on", "cpu": 12, "cores": 8, "load": 0.5, "mem": { "used": 1, "total": 2 }, "temp": { "c": 40, "label": "a,\"b\"" } }),
        json!({ "at": t0 + 90_000, "host": "gs", "state": "off" }),
    ];
    fs::write(
        dir.join(format!("{day1}.jsonl")),
        rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
    )
    .unwrap();
    fs::write(
        dir.join("2026-01-02.jsonl"),
        format!(
            "{}\n",
            json!({ "at": t0 + 86_400_000 + 5, "host": "gs", "state": "on", "cpu": 1 })
        ),
    )
    .unwrap();
}

#[test]
fn telemetry_export() {
    let env = TestEnv::new("telemetry");
    telemetry_rows(&env);
    let o = env.run(&["telemetry", "gs"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).lines().count(), 3);
    let o = env.run(&[
        "telemetry",
        "gs",
        "--from",
        "2026-01-01T00:01:00Z",
        "--to=2026-01-02",
    ]);
    assert_eq!(
        out(&o).lines().collect::<Vec<_>>(),
        vec![json!({ "at": 1_767_225_690_000u64, "host": "gs", "state": "off" }).to_string()]
    );
    let o = env.run(&["telemetry", "gs", "--csv", "--to", "2026-01-01T00:01:00Z"]);
    let lines: Vec<String> = out(&o).lines().map(str::to_string).collect();
    assert!(lines[0].starts_with("at,host,state,model,cpu,cores,load,mem.used,mem.total,"));
    assert_eq!(lines[0].split(',').count(), 32);
    assert!(
        lines[1].starts_with("1767225601000,gs,on,,12,8,0.5,1,2,,,40,\"a,\"\"b\"\"\","),
        "{}",
        lines[1]
    );
    for (args, msg) in [
        (
            &["telemetry"][..],
            "expected one device hostname or node name",
        ),
        (
            &["telemetry", "../gs"],
            "expected one device hostname or node name",
        ),
        (
            &["telemetry", "gs", "extra"],
            "expected one device hostname or node name",
        ),
        (
            &["telemetry", "gs", "--from", "2026-02-31"],
            "invalid date or zoned ISO timestamp: 2026-02-31",
        ),
        (
            &[
                "telemetry",
                "gs",
                "--from",
                "2026-01-02",
                "--to",
                "2026-01-01",
            ],
            "--from must be before --to",
        ),
        (&["telemetry", "gs", "--bogus"], "Unknown option '--bogus'"),
    ] {
        let o = env.run(args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(
            err(&o).starts_with(&format!("perch telemetry: {msg}")),
            "{args:?}: {}",
            err(&o)
        );
        assert!(err(&o).ends_with(
            "usage: perch telemetry <host> [--from YYYY-MM-DD|ISO] [--to YYYY-MM-DD|ISO] [--csv]\n"
        ));
    }
}

#[test]
fn corpus_commands() {
    use perch_stt::{DictationStore, SttClient, Take, TakeStatus};
    let env = TestEnv::new("corpus");
    let o = env.run(&["corpus", "manifest", "all.jsonl"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("No corpus directory yet: "));
    let o = env.run(&["corpus", "list"]);
    assert_eq!((o.status.code(), out(&o).as_str()), (Some(0), ""));
    fs::write(env.home.join("settings.json"), r#"{"stt":{"keepAudio":true}}"#).unwrap();
    let store = DictationStore::new(env.paths());
    let id = perch_core::fs_util::uuid_v4();
    let take = Take {
        id: id.clone(),
        started_at: 1_700_000_000_000,
        ended_at: 1_700_000_001_000,
        rate: 16_000,
        client: SttClient::Web,
        status: TakeStatus::Final,
        raw_text: Some("hello".into()),
        decode_ms: Some(1),
        last_partial: "he".into(),
    };
    store.store_take(take, vec![0u8; 32_000]).wait();
    store.flush();
    let o = env.run(&["dictation", "list"]);
    assert_eq!(
        out(&o),
        format!("{id} 2023-11-14T22:13:20+00:00 web final 1.00s unsent\n")
    );
    let o = env.run(&["corpus", "export", &id, "../x.wav"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("Use a simple basename ending in .wav."));
    let o = env.run(&["corpus", "export", &id, "copy.wav"]);
    assert!(o.status.success(), "{}", err(&o));
    let copy = env.home.join("perch-dictation/copy.wav");
    assert_eq!(out(&o).trim(), copy.to_str().unwrap());
    assert_eq!(mode(&copy), 0o600);
    let o = env.run(&["corpus", "manifest", "all.jsonl", "--candidates"]);
    assert!(
        out(&o).starts_with("0 rows: "),
        "unsent take is no candidate"
    );
    let o = env.run(&["corpus", "play", "00000000-0000-4000-8000-000000000000"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (Some(1), "No take with that ID.\n")
    );
    for args in [
        &["corpus"][..],
        &["corpus", "list", "x"],
        &["corpus", "export", "a"],
    ] {
        assert_eq!(
            env.run(args).status.code(),
            Some(2),
            "{args:?}: argparse usage errors exit 2"
        );
    }
}

#[test]
fn remote_ops() {
    let env = TestEnv::new("remote");
    let o = env.run(&["remote", "hello"]);
    assert!(o.status.success());
    let h: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(h["home"].as_str(), Some(env.home.to_str().unwrap()));
    assert_eq!(
        h["arch"].as_str(),
        Some(perch_core::node::host_arch().as_str())
    );
    assert_eq!(h["version"].as_str().map(str::len), Some(16));
    let o = env.run(&["remote", "frob"]);
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(
        serde_json::from_str::<Value>(&out(&o)).unwrap(),
        json!({ "ok": false, "error": "unknown op frob" })
    );
    let o = env.run(&["remote", "history", "nope"]);
    assert_eq!(
        serde_json::from_str::<Value>(&out(&o)).unwrap(),
        json!({ "ok": false, "error": "no such session" })
    );
    let o = env.run(&["remote", "kill", "__perch_view_1"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        serde_json::from_str::<Value>(&out(&o)).unwrap()["ok"],
        json!(false)
    );
    // sync: settings files written, a message to an agent queued, the device's hardware answered.
    fake_agent(&env, "nw", "idle");
    let req = json!({ "files": { "settings": "{\"userName\":\"Node\"}" },
        "msgs": { "nw": [{ "id": "mabc1", "ts": 1, "from": "boss", "kind": "message", "text": "hi" }] } });
    let o = env.run_stdin(&["remote", "sync"], &req.to_string());
    assert!(o.status.success(), "{}", err(&o));
    let r: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(r["ok"], json!(true));
    assert!(
        r["hw"]["cores"].as_u64().unwrap_or(0) > 0 && r["agents"]["nw"]["running"] == json!(true),
        "{r}"
    );
    assert!(
        fs::read_to_string(env.home.join("settings.json"))
            .unwrap()
            .contains("Node")
    );
    assert!(
        fs::read_dir(env.home.join("agents/nw/inbox"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with("-mabc1.json"))
    );
    let o = env.run_stdin(&["remote", "launch"], "{\"name\":\"boss\"}");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        serde_json::from_str::<Value>(&out(&o)).unwrap()["ok"],
        json!(false)
    );
}

#[test]
fn spawn_and_boss_refusals() {
    let env = TestEnv::new("spawn");
    let o = env.run(&["spawn", "w1"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o),
        "usage: perch spawn <name> <brief.md | -> [--node <node>] [--model provider/id] [--thinking level] [--identity <profile>] [--routine]\n"
    );
    for name in ["boss", "Bad_Name"] {
        let o = env.run_stdin(&["spawn", name, "-"], "brief");
        assert_eq!(o.status.code(), Some(1));
        assert_eq!(
            err(&o),
            "name must be lowercase letters, digits and dashes, and not 'boss'\n"
        );
    }
    let o = env.run_stdin(&["spawn", "w1", "-", "--node", "lap"], "brief");
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (Some(1), "no node \"lap\". Nodes: none\n")
    );
    let o = env.run(&["spawn", "w1", "/nonexistent/brief.md"]);
    assert_eq!(o.status.code(), Some(1));
    // A tmux session named boss without a perch boss.
    assert!(
        env.tmux(&["new-session", "-d", "-s", "boss", "sleep 60"])
            .status
            .success()
    );
    let o = env.run(&["boss"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (
            Some(1),
            "a tmux session named boss exists but runs no perch boss\n"
        )
    );
    // A running boss: just say so.
    fake_agent(&env, "boss", "idle");
    let o = env.run(&["boss"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(
        out(&o),
        format!(
            "boss is running (pid {}): tmux attach -t boss\n",
            std::process::id()
        )
    );
}

#[test]
fn node_commands_offline() {
    let env = TestEnv::new("node");
    let o = env.run(&["node"]);
    assert_eq!(
        out(&o),
        "no nodes. Add one: run node.sh on the device, then perch node add <name> <user@host>\n"
    );
    let o = env.run(&["node", "frob"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("usage: perch node add <name> <user@host> [...]"));
    for args in [
        &["node", "add", "Bad", "u@h"][..],
        &["node", "add", "lap", "nohost"],
        &["node", "add", "lap", "u@h", "--port", "x"],
    ] {
        let o = env.run(args);
        assert_eq!(o.status.code(), Some(1));
        assert!(
            err(&o).starts_with("usage: perch node add <name> <user@host> [--port 4322]"),
            "{args:?}"
        );
    }
    let o = env.run(&["node", "rm", "lap"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (Some(1), "no node lap\n")
    );
    let o = env.run(&["node", "ssh", "lap", "true"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (Some(1), "no node lap. Nodes: none\n")
    );
    let o = env.run(&["node", "key"]);
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].starts_with("ssh-ed25519 ") && lines[1].starts_with("SHA256:"),
        "{lines:?}"
    );
    assert_eq!(mode(&env.home.join("node")), 0o700);
    assert_eq!(mode(&env.home.join("node/id_ed25519")), 0o600);
    // A port nobody listens on: no host key, nothing pinned.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let o = env.run(&[
        "node",
        "add",
        "lap",
        "me@127.0.0.1",
        "--port",
        &port.to_string(),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with(&format!(
        "no ssh host key from 127.0.0.1:{port}: is perch-node on there and the port open?"
    )));
    assert!(!env.home.join("nodes.json").exists());
}

#[test]
fn runscripts_rewrites_run_sh() {
    let env = TestEnv::new("runscripts");
    env.fake_settings(json!({}));
    fake_agent(&env, "w1", "dead");
    let o = env.run(&["runscripts"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), format!("{:<16} worker in ~\n", "w1"));
    let run = env.home.join("agents/w1/run.sh");
    assert_eq!(mode(&run), 0o755);
    let script = fs::read_to_string(run).unwrap();
    assert!(
        script.contains("OOMPolicy=continue")
            && script.contains(&format!("export PERCH_TMUX_SOCKET='{}'", env.socket))
    );
}

#[test]
fn web_flag_refusals() {
    let mut env = TestEnv::new("web-flags");
    env.set("PERCH_HOST", "0.0.0.0");
    let o = env.run(&["web"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("perch web: perch has no login"));
    env.set("PERCH_HOST", "127.0.0.1");
    env.set("PERCH_PORT", "nope");
    let o = env.run(&["web"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (Some(1), "perch web: PERCH_PORT: nope is not a port\n")
    );
    env.set("PERCH_HOST", "my-host.example");
    env.set("PERCH_PORT", "0");
    let o = env.run(&["web"]);
    assert_eq!(
        (o.status.code(), err(&o).as_str()),
        (
            Some(1),
            "perch web: PERCH_HOST: my-host.example is not an IP address\n"
        )
    );
}

#[test]
fn hw_ext_bridge_and_stt_worker() {
    let env = TestEnv::new("internal");
    let o = env.run(&["hw"]);
    assert!(o.status.success());
    let hw: Value = serde_json::from_str(&out(&o)).unwrap();
    assert!(
        hw["cores"].as_u64().unwrap() > 0 && hw["mem"]["total"].as_f64().unwrap() > 0.0,
        "{hw}"
    );
    // ext-bridge: an init line in, a ready line out; it ends with stdin.
    let init = json!({ "type": "init", "pid": 4242, "ppid": 1, "uptimeMs": 10, "envRole": "worker", "envName": "w9", "columns": 80 });
    let o = env.run_stdin(&["ext-bridge"], &format!("{init}\n"));
    assert!(o.status.success(), "{}", err(&o));
    let first: Value = serde_json::from_str(out(&o).lines().next().unwrap()).unwrap();
    assert_eq!(
        (
            first["type"].as_str(),
            first["mode"].as_str(),
            first["name"].as_str()
        ),
        (Some("ready"), Some("worker"), Some("w9"))
    );
    let tools: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tools, vec!["report", "ask_boss", "schedule"]);
    // stt-worker without a model: one fatal line, exit 1 (the web server shows it).
    let o = env.run(&["stt-worker"]);
    assert_eq!(o.status.code(), Some(1));
    let fatal: Value = serde_json::from_str(out(&o).trim()).unwrap();
    assert_eq!(
        fatal["fatal"].as_str(),
        Some("no speech model in (PERCH_STT_MODEL not set): run scripts/prepare-stt.sh")
    );
}

#[test]
fn node_sh_refuses_before_writing() {
    let mut env = TestEnv::new("node-sh");
    let script = common::repo_root().join("scripts/node.sh");
    let run = |env: &TestEnv, body: &str, extra: &[(&str, &str)]| {
        let f = env.root.join("node.sh");
        fs::write(&f, body).unwrap();
        let mut c = std::process::Command::new("bash");
        c.arg(&f)
            .env_clear()
            .envs(env.vars.iter().map(|(k, v)| (k, v)));
        for (k, v) in extra {
            c.env(k, v);
        }
        c.output().unwrap()
    };
    let src = fs::read_to_string(&script).unwrap();
    let o = run(&env, &src, &[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o),
        "perch node: no boss key in this script; fetch it from the dashboard's /node.sh\n"
    );
    // With a key: an address that is not Tailscale's (or loopback for tests) is refused.
    let keyed = src
        .replace(
            "__PERCH_NODE_KEY__",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample perch",
        )
        .replace("__PERCH_NODE_FROM__", "100.64.0.1");
    let home = env.user_home.to_string_lossy().into_owned();
    env.set("PERCH_NODE_HOME", &format!("{home}/.perch"));
    let o = run(&env, &keyed, &[("PERCH_NODE_LISTEN", "192.168.1.5")]);
    assert_eq!(o.status.code(), Some(1));
    let e = err(&o);
    assert!(
        e.ends_with("perch node: 192.168.1.5 is not a Tailscale address\n"),
        "{e}"
    );
    let o = run(&env, &keyed, &[("PERCH_NODE_LISTEN", "100.200.0.1")]);
    let e = err(&o);
    assert!(
        e.ends_with("perch node: 100.200.0.1 is not a Tailscale address\n"),
        "{e}"
    );
    assert!(!env.user_home.join(".perch").exists(), "nothing written");
}

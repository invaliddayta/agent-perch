//! End-to-end CLI tests for `perch identity-exec` bwrap sandboxing across
//! built-in `none` and `host` profiles plus declarative `~/.perch/sandboxes.json` profiles,
//! tamper resistance, symlinked skills, SSH hiding on nodes, and broker-scoped reviews/schedules.
mod common;

use common::{TestEnv, err, out};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn setup_fake_home(
    root: &Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let home = root.join("u");
    let perch = home.join(".perch");
    let pi = home.join(".pi/agent");
    let xdg = root.join("run");

    // Sensitive host paths that must never be visible to sandboxed workers.
    fs::create_dir_all(home.join(".secrets")).unwrap();
    fs::write(home.join(".secrets/master.key"), "top-secret").unwrap();
    fs::create_dir_all(perch.join("tls")).unwrap();
    fs::write(perch.join("tls/key.pem"), "tls-secret").unwrap();
    fs::create_dir_all(perch.join("vault")).unwrap();
    fs::write(perch.join("vault/pin"), "vault-secret").unwrap();
    fs::create_dir_all(perch.join("node")).unwrap();
    fs::write(perch.join("node/id_ed25519"), "node-secret").unwrap();
    fs::create_dir_all(perch.join("approvals")).unwrap();
    fs::write(perch.join("approvals/secret.json"), "{}").unwrap();
    fs::write(perch.join("chat.jsonl"), "{\"secret\":true}\n").unwrap();
    fs::write(perch.join("RULES.md"), "rules").unwrap();
    fs::write(perch.join("settings.json"), "{}").unwrap();

    // Agent dirs: own worker, sibling worker, boss.
    let w1 = perch.join("agents/w1");
    fs::create_dir_all(&w1).unwrap();
    fs::write(w1.join("run.sh"), "#!/bin/sh\necho orig\n").unwrap();
    fs::write(w1.join("brief.md"), "orig brief").unwrap();
    fs::write(w1.join("bash-env.sh"), "# hook\n").unwrap();

    let sibling = perch.join("agents/sibling");
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("brief.md"), "sibling-secret").unwrap();

    let boss = perch.join("agents/boss");
    fs::create_dir_all(boss.join("inbox")).unwrap();
    fs::write(boss.join("run.sh"), "boss-secret").unwrap();

    // ~/.pi/agent layout + skills.
    fs::create_dir_all(pi.join("sessions")).unwrap();
    fs::create_dir_all(pi.join("pi-subagents")).unwrap();
    fs::write(pi.join("settings.json"), "{\"ro\":true}").unwrap();
    fs::write(pi.join("auth.json"), "{\"token\":\"old\"}").unwrap();
    for skill in ["agent-search", "agent-browser", "deploy-ops", "private-comms"] {
        let dir = pi.join("skills").join(skill);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("# {skill}\n")).unwrap();
    }

    // ~/.local/bin tools.
    for tool in ["pi", "gh", "agent-browser", "deploy-cli", "private-mail"] {
        write_exec(&home.join(".local/bin").join(tool), "#!/bin/sh\necho ok\n");
    }

    // Profile-specific data/config directories and runtime sockets.
    fs::create_dir_all(home.join(".config/deploy-cli")).unwrap();
    fs::write(home.join(".config/deploy-cli/config.json"), "{\"env\":\"staging\"}\n").unwrap();
    fs::create_dir_all(home.join(".local/state/deploy-cli")).unwrap();
    fs::create_dir_all(home.join(".local/state/vault-daemon")).unwrap();
    fs::write(home.join(".local/state/vault-daemon/vault.db"), "vault-secret").unwrap();

    fs::create_dir_all(xdg.join("vault")).unwrap();
    fs::write(xdg.join("vault/daemon.sock"), "UNSCOPED").unwrap();
    fs::create_dir_all(xdg.join("vault-profiles/ops")).unwrap();
    fs::write(xdg.join("vault-profiles/ops/daemon.sock"), "SCOPED-ops").unwrap();
    fs::write(xdg.join("host-only-token"), "secret-runtime").unwrap();

    // Declarative sandbox profiles in ~/.perch/sandboxes.json.
    fs::write(
        perch.join("sandboxes.json"),
        serde_json::json!({
            "profiles": {
                "none": {
                    "bins": ["pi", "gh", "agent-browser"],
                    "skills": ["agent-search", "agent-browser"],
                    "hideSshOnNodes": true
                },
                "ops": {
                    "bins": ["pi", "gh", "deploy-cli"],
                    "skills": ["agent-search", "deploy-ops"],
                    "roBinds": [".config/deploy-cli"],
                    "rwBinds": [".local/state/deploy-cli"],
                    "runtimeBinds": [{ "from": "vault-profiles/ops", "to": "vault" }],
                    "env": { "VAULT_SOCK": "$XDG_RUNTIME_DIR/vault/daemon.sock" },
                    "hideSshOnNodes": false
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    (home, perch, pi, xdg)
}

fn run_id_exec(
    home: &Path,
    perch: &Path,
    pi: &Path,
    xdg: &Path,
    identity: &str,
    agent: &str,
    script: &str,
) -> std::process::Output {
    let mut cmd = Command::new(common::perch_bin());
    cmd.env_clear();
    cmd.env("HOME", home);
    cmd.env("PERCH_HOME", perch);
    cmd.env("PI_CODING_AGENT_DIR", pi);
    cmd.env("XDG_RUNTIME_DIR", xdg);
    cmd.env("PATH", std::env::var("PATH").unwrap_or_default());
    cmd.args([
        "identity-exec",
        identity,
        "--agent",
        agent,
        "--",
        "/bin/sh",
        "-eu",
        "-c",
        script,
    ]);
    cmd.output().unwrap()
}

#[test]
fn identity_exec_enforces_sandbox_and_declarative_profiles() {
    if perch_core::identity::bwrap_usable().is_none() {
        return;
    }
    let env = TestEnv::new("id-sandbox");
    let (home, perch, pi, xdg) = setup_fake_home(&env.root);

    // 1. `none`: tamper resistance, hidden host secrets, allowlisted bins/skills only.
    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "none",
        "w1",
        r#"
set -eu
test "$PERCH_IDENTITY" = "none"
# Sensitive host paths hidden
test ! -e "$HOME/.secrets/master.key"
test ! -e "$PERCH_HOME/tls/key.pem"
test ! -e "$PERCH_HOME/vault/pin"
test ! -e "$PERCH_HOME/node/id_ed25519"
test ! -e "$PERCH_HOME/approvals/secret.json"
test ! -e "$PERCH_HOME/chat.jsonl"
test ! -e "$PERCH_HOME/agents/sibling/brief.md"
test ! -e "$PERCH_HOME/agents/boss/run.sh"
test ! -e "$XDG_RUNTIME_DIR/vault/daemon.sock"
test ! -e "$XDG_RUNTIME_DIR/vault-profiles"
test ! -e "$XDG_RUNTIME_DIR/host-only-token"
test ! -e "$HOME/.config/deploy-cli"
test ! -e "$HOME/.local/state/vault-daemon"
# Own run.sh, brief.md, bash-env.sh are read-only (tamper resistant)
! sh -c 'echo pwn >> "$PERCH_HOME/agents/w1/run.sh"' 2>/dev/null
! sh -c 'echo pwn >> "$PERCH_HOME/agents/w1/brief.md"' 2>/dev/null
! sh -c 'echo pwn >> "$PERCH_HOME/agents/w1/bash-env.sh"' 2>/dev/null
# Can write to own agent dir and boss inbox
echo ok > "$PERCH_HOME/agents/w1/status.json"
echo msg > "$PERCH_HOME/agents/boss/inbox/m1.json"
# Pi dir: settings ro, auth + sessions rw
test -f "$PI_CODING_AGENT_DIR/settings.json"
! sh -c 'echo pwn > "$PI_CODING_AGENT_DIR/settings.json"' 2>/dev/null
echo '{"token":"new"}' > "$PI_CODING_AGENT_DIR/auth.json"
echo s1 > "$PI_CODING_AGENT_DIR/sessions/s1"
# Allowlisted bins & skills only
test -x "$HOME/.local/bin/pi"
test -x "$HOME/.local/bin/gh"
test ! -e "$HOME/.local/bin/deploy-cli"
test ! -e "$HOME/.local/bin/private-mail"
test -f "$PI_CODING_AGENT_DIR/skills/agent-search/SKILL.md"
test ! -e "$PI_CODING_AGENT_DIR/skills/deploy-ops"
test ! -e "$PI_CODING_AGENT_DIR/skills/private-comms"
echo NONE_OK
"#,
    );
    assert!(o.status.success(), "none failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "NONE_OK");

    // 2. Declarative `ops` profile from sandboxes.json: scoped socket, ro/rw binds, custom env.
    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "ops",
        "w1",
        r#"
set -eu
test "$PERCH_IDENTITY" = "ops"
test "$VAULT_SOCK" = "$XDG_RUNTIME_DIR/vault/daemon.sock"
test "$(cat "$VAULT_SOCK")" = "SCOPED-ops"
test ! -e "$XDG_RUNTIME_DIR/vault-profiles"
test -x "$HOME/.local/bin/deploy-cli"
test ! -e "$HOME/.local/bin/private-mail"
test -f "$PI_CODING_AGENT_DIR/skills/deploy-ops/SKILL.md"
test ! -e "$PI_CODING_AGENT_DIR/skills/private-comms"
test -f "$HOME/.config/deploy-cli/config.json"
! sh -c 'echo tamper > "$HOME/.config/deploy-cli/config.json"' 2>/dev/null
echo state > "$HOME/.local/state/deploy-cli/run.log"
test ! -e "$HOME/.local/state/vault-daemon"
echo OPS_OK
"#,
    );
    assert!(o.status.success(), "ops failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "OPS_OK");

    // 3. Unknown profile fails closed.
    let o = run_id_exec(&home, &perch, &pi, &xdg, "nonexistent", "w1", "echo nope");
    assert!(!o.status.success(), "unknown profile must fail");
    assert!(err(&o).contains("unknown sandbox profile"), "stderr={}", err(&o));

    // 4. `host`: unsandboxed exec sees full host HOME.
    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "host",
        "w1",
        r#"
set -eu
test "$PERCH_IDENTITY" = "host"
test -f "$HOME/.secrets/master.key"
test -f "$PERCH_HOME/tls/key.pem"
echo HOST_OK
"#,
    );
    assert!(o.status.success(), "host failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "HOST_OK");
}

#[test]
fn identity_exec_hides_ssh_on_nodes_when_configured() {
    if perch_core::identity::bwrap_usable().is_none() {
        return;
    }
    let env = TestEnv::new("id-node-ssh");
    let (home, perch, pi, xdg) = setup_fake_home(&env.root);
    fs::create_dir_all(home.join(".ssh")).unwrap();
    fs::write(home.join(".ssh/id_ed25519"), "fake-key").unwrap();

    // Non-node host: `none` sees ro ~/.ssh.
    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "none",
        "w1",
        r#"test -f "$HOME/.ssh/id_ed25519" && echo HUB_SSH_OK"#,
    );
    assert!(o.status.success(), "hub ssh check failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "HUB_SSH_OK");

    // Node host via PERCH_NODE=1: `none` hides ~/.ssh.
    let mut cmd = Command::new(common::perch_bin());
    cmd.env_clear()
        .env("HOME", &home)
        .env("PERCH_HOME", &perch)
        .env("PI_CODING_AGENT_DIR", &pi)
        .env("XDG_RUNTIME_DIR", &xdg)
        .env("PERCH_NODE", "1")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .args([
            "identity-exec",
            "none",
            "--agent",
            "w1",
            "--",
            "/bin/sh",
            "-eu",
            "-c",
            r#"test ! -e "$HOME/.ssh" && echo NODE_ENV_HIDDEN"#,
        ]);
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "node env none ssh check failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "NODE_ENV_HIDDEN");

    // Node host via <perch>/node/sshd_config: `none` hides ~/.ssh while `ops` (hideSshOnNodes=false) sees it.
    fs::create_dir_all(perch.join("node")).unwrap();
    fs::write(perch.join("node/sshd_config"), "Port 4322\n").unwrap();
    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "none",
        "w1",
        r#"test ! -e "$HOME/.ssh" && echo NODE_CFG_HIDDEN"#,
    );
    assert!(o.status.success(), "node cfg none ssh check failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "NODE_CFG_HIDDEN");

    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "ops",
        "w1",
        r#"test -f "$HOME/.ssh/id_ed25519" && echo NODE_OPS_SSH_OK"#,
    );
    assert!(o.status.success(), "node ops ssh check failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "NODE_OPS_SSH_OK");
}

#[test]
fn identity_exec_concurrent_spawns_do_not_truncate_launchers_and_refuse_zero_byte_pi() {
    if perch_core::identity::bwrap_usable().is_none() {
        return;
    }
    let env = TestEnv::new("id-zero-guard");
    let (home, perch, pi, xdg) = setup_fake_home(&env.root);
    let lbin = home.join(".local/bin");
    fs::create_dir_all(perch.join("agents/w2")).unwrap();

    for name in ["pi", "gh"] {
        write_exec(&lbin.join(name), &format!("#!/bin/sh\necho init-{name}\n"));
    }
    let o = run_id_exec(&home, &perch, &pi, &xdg, "none", "w1", "true");
    assert!(o.status.success(), "seed failed: {}", err(&o));

    let path_val = format!("{}:{}", lbin.display(), std::env::var("PATH").unwrap_or_default());
    for round in 0..10 {
        for name in ["pi", "gh"] {
            let tmp = lbin.join(format!(".{name}.new"));
            write_exec(&tmp, &format!("#!/bin/sh\n# r{round}\necho ok-{name}\n"));
            fs::rename(&tmp, lbin.join(name)).unwrap();
        }
        let spawn_one = |agent: &str| {
            let mut c = Command::new(common::perch_bin());
            c.env_clear()
                .env("HOME", &home)
                .env("PERCH_HOME", &perch)
                .env("PI_CODING_AGENT_DIR", &pi)
                .env("XDG_RUNTIME_DIR", &xdg)
                .env("PATH", &path_val)
                .args(["identity-exec", "none", "--agent", agent, "--", "pi", "--version"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            c.spawn().unwrap()
        };
        let c1 = spawn_one("w1");
        let c2 = spawn_one("w2");
        let o1 = c1.wait_with_output().unwrap();
        let o2 = c2.wait_with_output().unwrap();
        assert!(o1.status.success(), "w1 failed on round {round}: {}", err(&o1));
        assert!(o2.status.success(), "w2 failed on round {round}: {}", err(&o2));
        assert_eq!(out(&o1).trim(), "ok-pi");
        assert_eq!(out(&o2).trim(), "ok-pi");
        for name in ["pi", "gh"] {
            let sz = fs::metadata(lbin.join(name)).unwrap().len();
            assert!(sz > 0, "{name} truncated to 0 bytes on round {round}");
        }
    }

    // If pi IS 0 bytes, identity-exec must fail non-zero.
    write_exec(&lbin.join("pi"), "");
    let mut c = Command::new(common::perch_bin());
    c.env_clear()
        .env("HOME", &home)
        .env("PERCH_HOME", &perch)
        .env("PI_CODING_AGENT_DIR", &pi)
        .env("XDG_RUNTIME_DIR", &xdg)
        .env("PATH", &path_val)
        .args(["identity-exec", "none", "--agent", "w1", "--", "pi", "--version"]);
    let o = c.output().unwrap();
    assert!(!o.status.success(), "0-byte pi must not exit 0");
    assert!(err(&o).contains("0 bytes"), "stderr should mention 0 bytes: {}", err(&o));

    // `perch spawn` also refuses a 0-byte pi up front before creating a tmux session.
    let brief_file = env.root.join("zero-brief.md");
    fs::write(&brief_file, "# test brief\n").unwrap();
    let mut sp = Command::new(common::perch_bin());
    sp.env_clear()
        .env("HOME", &home)
        .env("PERCH_HOME", &perch)
        .env("PERCH_TMUX_SOCKET", &env.socket)
        .env("PI_CODING_AGENT_DIR", &pi)
        .env("XDG_RUNTIME_DIR", &xdg)
        .env("PATH", &path_val)
        .args(["spawn", "broken-zero", brief_file.to_str().unwrap()]);
    let o = sp.output().unwrap();
    assert!(!o.status.success(), "spawn with 0-byte pi must fail");
    assert!(err(&o).contains("0 bytes"), "spawn stderr should mention 0 bytes: {}", err(&o));
}

#[test]
fn identity_exec_resolves_symlinked_skills_outside_sandbox() {
    if perch_core::identity::bwrap_usable().is_none() {
        return;
    }
    let env = TestEnv::new("id-symlink-skills");
    let (home, perch, pi, xdg) = setup_fake_home(&env.root);

    let unmounted = home.join("unmounted-repo/skills");
    let search = unmounted.join("agent-search");
    let ops_skill = unmounted.join("deploy-ops");
    let private_skill = unmounted.join("private-comms");
    for (dir, body) in [
        (&search, "# agent-search\n"),
        (&ops_skill, "# deploy-ops\n"),
        (&private_skill, "# private-comms\n"),
    ] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("SKILL.md"), body).unwrap();
    }
    for s in ["agent-search", "deploy-ops", "private-comms"] {
        let _ = fs::remove_dir_all(pi.join("skills").join(s));
    }
    std::os::unix::fs::symlink(&search, pi.join("skills/agent-search")).unwrap();
    std::os::unix::fs::symlink(&ops_skill, pi.join("skills/deploy-ops")).unwrap();
    std::os::unix::fs::symlink(&private_skill, pi.join("skills/private-comms")).unwrap();
    // Dangling allowed skill symlink must be skipped cleanly.
    let _ = fs::remove_dir_all(pi.join("skills/agent-browser"));
    std::os::unix::fs::symlink(unmounted.join("gone"), pi.join("skills/agent-browser")).unwrap();

    // `none`: sees agent-search even though ~/unmounted-repo is hidden; stays ro; hides ops/private.
    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "none",
        "w1",
        r#"
set -eu
test ! -e "$HOME/unmounted-repo"
grep -q "agent-search" "$PI_CODING_AGENT_DIR/skills/agent-search/SKILL.md"
! sh -c 'echo tamper >> "$PI_CODING_AGENT_DIR/skills/agent-search/SKILL.md"' 2>/dev/null
! sh -c 'touch "$PI_CODING_AGENT_DIR/skills/evil"' 2>/dev/null
test ! -e "$PI_CODING_AGENT_DIR/skills/deploy-ops"
test ! -e "$PI_CODING_AGENT_DIR/skills/private-comms"
test ! -e "$PI_CODING_AGENT_DIR/skills/agent-browser"
echo SYMLINK_NONE_OK
"#,
    );
    assert!(o.status.success(), "none symlink skill check failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "SYMLINK_NONE_OK");

    // `ops`: sees agent-search and deploy-ops; still hides private-comms.
    let o = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "ops",
        "w1",
        r#"
set -eu
test ! -e "$HOME/unmounted-repo"
grep -q "agent-search" "$PI_CODING_AGENT_DIR/skills/agent-search/SKILL.md"
grep -q "deploy-ops" "$PI_CODING_AGENT_DIR/skills/deploy-ops/SKILL.md"
test ! -e "$PI_CODING_AGENT_DIR/skills/private-comms"
echo SYMLINK_OPS_OK
"#,
    );
    assert!(o.status.success(), "ops symlink skill check failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "SYMLINK_OPS_OK");
}

#[test]
fn jobd_wrap_none_allows_review_add_without_exposing_perch_reviews() {
    if perch_core::identity::bwrap_usable().is_none() {
        return;
    }
    let env = TestEnv::new("jobd-review-none");
    let (home, perch, pi, xdg) = setup_fake_home(&env.root);
    let fake_job = env.root.join("fake-job");
    write_exec(&fake_job, "#!/bin/sh\nexit 0\n");

    let host_paths = perch_core::Paths::new(&perch);
    let other_png = env.root.join("other-secret.png");
    let mut png_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    png_bytes.extend_from_slice(&[0u8; 32]);
    fs::write(&other_png, &png_bytes).unwrap();
    let other_rev = perch_core::reviews::add_review(&host_paths, "Secret", "Private", "other-w", &[&other_png]).unwrap();

    let worker_png = perch.join("agents/w1/sample.png");
    fs::write(&worker_png, &png_bytes).unwrap();
    fs::copy(common::perch_bin(), home.join(".local/bin/perch")).unwrap();
    fs::set_permissions(home.join(".local/bin/perch"), fs::Permissions::from_mode(0o755)).unwrap();

    // Allow perch binary in `none` for this test
    fs::write(
        perch.join("sandboxes.json"),
        serde_json::json!({
            "profiles": {
                "none": {
                    "bins": ["pi", "gh", "perch"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let path_val = format!(
        "{}:{}",
        home.join(".local/bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let script = format!(
        r#"
set -eu
test -n "${{PERCH_JOB_SOCKET:-}}"
test ! -e "$PERCH_HOME/reviews"
! sh -c 'mkdir -p "$PERCH_HOME/reviews/evil"' 2>/dev/null
perch review add --from w1 "Render check" "Check look" "{}"
! perch review add --from other-w "Spoof" "Nope" "{}" 2>/dev/null
! perch review add "Leak" "Nope" "$PERCH_HOME/tls/key.pem" 2>/dev/null
! perch review release "{}" 0 2>/dev/null
echo JOBD_REVIEW_OK
"#,
        worker_png.display(),
        worker_png.display(),
        other_rev.id
    );

    let mut cmd = Command::new(common::perch_bin());
    cmd.env_clear()
        .env("HOME", &home)
        .env("PERCH_HOME", &perch)
        .env("PI_CODING_AGENT_DIR", &pi)
        .env("XDG_RUNTIME_DIR", &xdg)
        .env("PERCH_JOB_RUNNER", &fake_job)
        .env("PATH", &path_val)
        .args(["jobd-wrap", "none", "w1", "--", "/bin/sh", "-eu", "-c", &script]);
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "jobd-wrap review failed: {}\nstdout: {}", err(&o), out(&o));
    assert!(out(&o).contains("Queued for Overview"), "stdout={}", out(&o));
    assert!(out(&o).contains("JOBD_REVIEW_OK"), "stdout={}", out(&o));

    let pending = perch_core::reviews::pending_reviews(&host_paths);
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|r| r.id == other_rev.id && r.source == "other-w"));
    assert!(pending.iter().any(|r| r.title == "Render check" && r.source == "w1"));
}

#[test]
fn jobd_wrap_none_allows_self_schedule_only() {
    if perch_core::identity::bwrap_usable().is_none() {
        return;
    }
    let env = TestEnv::new("jobd-sched-none");
    let (home, perch, pi, xdg) = setup_fake_home(&env.root);
    let fake_job = env.root.join("fake-job");
    write_exec(&fake_job, "#!/bin/sh\nexit 0\n");

    let host_paths = perch_core::Paths::new(&perch);
    let now = perch_core::fs_util::now_ms();
    let boss_entry = perch_core::schedule::add_one_off(
        &host_paths,
        "+3h",
        "boss",
        "Boss secret reminder",
        Some("boss-only".into()),
        None,
        "boss",
        now,
    )
    .unwrap();

    fs::copy(common::perch_bin(), home.join(".local/bin/perch")).unwrap();
    fs::set_permissions(home.join(".local/bin/perch"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        perch.join("sandboxes.json"),
        serde_json::json!({
            "profiles": {
                "none": {
                    "bins": ["pi", "gh", "perch"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let path_val = format!(
        "{}:{}",
        home.join(".local/bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let script = format!(
        r#"
set -eu
test -n "${{PERCH_JOB_SOCKET:-}}"
! sh -c 'echo evil > "$PERCH_HOME/schedule.json"' 2>/dev/null
! perch at +1h boss "spoof boss" 2>/dev/null
! perch every "*-*-* 08:00:00" w1 --spawn /tmp/brief.md 2>/dev/null
out=$(perch at +1h w1 "wake myself up" --label my-wake)
echo "$out" | grep -q "Scheduled sch-"
id=$(echo "$out" | awk '{{print $2}}')
list=$(perch schedule list)
echo "$list" | grep -q "$id"
! echo "$list" | grep -q "Boss secret reminder"
! perch schedule rm "{}" 2>/dev/null
perch schedule rm "$id" | grep -q "Cancelled"
echo JOBD_SCHEDULE_OK
"#,
        boss_entry.id
    );

    let mut cmd = Command::new(common::perch_bin());
    cmd.env_clear()
        .env("HOME", &home)
        .env("PERCH_HOME", &perch)
        .env("PERCH_NAME", "w1")
        .env("PERCH_TMUX_SOCKET", &env.socket)
        .env("PI_CODING_AGENT_DIR", &pi)
        .env("XDG_RUNTIME_DIR", &xdg)
        .env("PERCH_JOB_RUNNER", &fake_job)
        .env("PATH", &path_val)
        .args(["jobd-wrap", "none", "w1", "--", "/bin/sh", "-eu", "-c", &script]);
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "jobd-wrap schedule failed: {}\nstdout: {}", err(&o), out(&o));
    assert!(out(&o).contains("JOBD_SCHEDULE_OK"), "stdout={}", out(&o));

    let entries = perch_core::schedule::list_entries(&host_paths, false);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, boss_entry.id);
}

#[test]
fn identity_exec_honors_workspace_roots_and_masks_tmux() {
    if perch_core::identity::bwrap_usable().is_none() {
        return;
    }
    let env = TestEnv::new("id-ws-tmux");
    let (home, perch, pi, xdg) = setup_fake_home(&env.root);
    fs::create_dir_all(home.join("projects/demo")).unwrap();
    fs::create_dir_all(home.join("code/demo")).unwrap();
    let uid = fs::metadata(&env.root).unwrap().uid();
    let tmux_tmp = env.root.join("tmux-tmp");
    let tmux_dir = tmux_tmp.join(format!("tmux-{uid}"));
    fs::create_dir_all(&tmux_dir).unwrap();
    fs::write(tmux_dir.join("default"), "fake-tmux-socket").unwrap();

    // 1. Custom workspaceRoots without profiles.none: ~/code visible+writable, ~/projects hidden.
    fs::write(perch.join("sandboxes.json"), r#"{"workspaceRoots":["code"]}"#).unwrap();
    let mut cmd = Command::new(common::perch_bin());
    let script = format!(
        r#"
test -z "${{TMUX:-}}"
test -z "${{TMUX_PANE:-}}"
test ! -e "{td}/default"
! sh -c 'echo x > "{td}/probe"' 2>/dev/null
test -d "$HOME/code/demo"
echo ok > "$HOME/code/demo/written.txt"
test ! -e "$HOME/projects/demo"
echo WS_TMUX_OK
"#,
        td = tmux_dir.display()
    );
    cmd.env_clear()
        .env("HOME", &home)
        .env("PERCH_HOME", &perch)
        .env("PI_CODING_AGENT_DIR", &pi)
        .env("XDG_RUNTIME_DIR", &xdg)
        .env("TMUX_TMPDIR", &tmux_tmp)
        .env("TMUX", format!("{}/default,123,0", tmux_dir.display()))
        .env("TMUX_PANE", "%1")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .args(["identity-exec", "none", "--agent", "w1", "--", "/bin/sh", "-eu", "-c", &script]);
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "workspaceRoots/tmux test failed: {}", err(&o));
    assert_eq!(out(&o).trim(), "WS_TMUX_OK");

    // 2. Copying examples/sandboxes.json preserves built-in none with projects visible+writable.
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/sandboxes.json");
    fs::copy(&example_path, perch.join("sandboxes.json")).unwrap();
    let o2 = run_id_exec(
        &home,
        &perch,
        &pi,
        &xdg,
        "none",
        "w1",
        r#"
set -eu
test -d "$HOME/projects/demo"
echo ok > "$HOME/projects/demo/written.txt"
test ! -e "$HOME/code/demo"
echo EXAMPLE_OK
"#,
    );
    assert!(o2.status.success(), "example sandboxes.json failed: {}", err(&o2));
    assert_eq!(out(&o2).trim(), "EXAMPLE_OK");
}

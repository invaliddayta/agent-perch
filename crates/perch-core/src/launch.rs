//! Start and resume agents (boss or worker) as interactive `pi` in their own tmux session,
//! wrapped in an OOM-safe `systemd-run --user --scope` via `run.sh`.

use crate::fs_util::{is_running, read_json, read_text, write_json, write_text};
use crate::node::{
    app_root, get_node, kick, load_nodes, ready_node, remote_op, resume_remote, shell_quote,
    synced_files,
};
use crate::paths::{expand_home, pi_dir, Paths};
use crate::store::{
    agent_node, append_chat, drop_stale_controls, is_valid_name, list_agents, load_settings, read_status,
    worker_choice,
};
use crate::tmux::{has_session, is_shell_command, list_pane_commands, new_session, tmux};
use perch_types::*;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// An inherited `PERCH_EXT` counts only while it exists and is not an older Nix store path
/// superseded by `root` (for example when an unreloaded boss still points at an older
/// `/nix/store/<hash>/pi-ext/perch.ts`).
fn pick_ext(env: Option<&str>, root: &std::path::Path) -> PathBuf {
    let from_root = root.join("pi-ext").join("perch.ts");
    match env.filter(|v| !v.is_empty()).map(PathBuf::from) {
        Some(p) if p.starts_with("/nix/store/") && from_root.is_file() => from_root,
        Some(p) if p.exists() => p,
        _ => from_root,
    }
}

/// Global loader written by `perch install` into `~/.pi/agent/extensions/perch.ts`.
pub fn global_ext_path() -> PathBuf {
    pi_dir().join("extensions").join("perch.ts")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOptions {
    pub name: String,
    pub role: Role,
    pub choice: ModelChoice,
    pub start_dir: String,
    /// First message for a new conversation (ignored when resuming).
    pub prompt: Option<String>,
    /// Resume this session file instead of the agent's own session dir (adopting).
    pub session_file: Option<String>,
    /// Security identity for workers (`None` = legacy unsandboxed worker or boss).
    pub identity: Option<Identity>,
    /// True for scheduled routine workers (`perch spawn --routine`): exports `PERCH_ROUTINE=1`
    /// and exits cleanly on `code == 0` instead of keeping an interactive tmux shell open.
    pub routine: bool,
}

fn perch_bin_for_script() -> String {
    if let Ok(b) = std::env::var("PERCH_BIN")
        && !b.is_empty()
    {
        return b;
    }
    if let Some(cur) = crate::node::deployed_current_root() {
        return cur.join("bin/perch").to_string_lossy().into_owned();
    }
    if let Ok(exe) = std::env::current_exe()
        && exe.file_name().and_then(|n| n.to_str()) == Some("perch")
    {
        return exe.to_string_lossy().into_owned();
    }
    "perch".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

impl LaunchResult {
    pub fn ok(session: Option<String>) -> Self {
        Self { ok: true, error: None, session }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, error: Some(msg.into()), session: None }
    }
}

/// Generate `agents/<name>/run.sh` with `systemd-run` `OOMPolicy=continue`,
/// `PERCH_SCOPE_PROPS`, and global loader dedup.
pub fn run_script(paths: &Paths, o: &LaunchOptions) -> String {
    let pi_args_raw = std::env::var("PERCH_PI_ARGS").unwrap_or_default();
    let args: Vec<&str> = pi_args_raw.split_whitespace().collect();
    let extra = args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
    // With the global loader installed, `-e` would load perch twice unless extensions are disabled.
    let via_e = !global_ext_path().exists() || args.iter().any(|a| *a == "--no-extensions" || *a == "-ne");
    let settings = load_settings(paths);
    let scope_props_raw = std::env::var("PERCH_SCOPE_PROPS").unwrap_or_default();
    let props: String = scope_props_raw.split_whitespace().map(|x| format!(" -p {}", shell_quote(x))).collect();

    let ext = pick_ext(std::env::var("PERCH_EXT").ok().as_deref(), &app_root()).to_string_lossy().into_owned();
    let sess_dir = paths.session_dir(&o.name).to_string_lossy().into_owned();
    let worker_identity = if o.role == Role::Worker { o.identity.as_ref() } else { None };
    let mut common_parts: Vec<String> = vec!["\"${scope[@]}\"".into()];
    if let Some(id) = worker_identity
        && id.is_sandboxed()
    {
        common_parts.push(shell_quote(&perch_bin_for_script()));
        if settings.job_broker {
            common_parts.push("jobd-wrap".into());
            common_parts.push(shell_quote(id.as_str()));
        } else {
            common_parts.push("identity-exec".into());
            common_parts.push(shell_quote(id.as_str()));
            common_parts.push("--agent".into());
        }
        common_parts.push(shell_quote(&o.name));
        common_parts.push("--".into());
    }
    common_parts.push("pi".into());
    if !o.choice.model.is_empty() {
        common_parts.push(format!("--model {}", shell_quote(&o.choice.model)));
    }
    if !o.choice.thinking.is_empty() {
        common_parts.push(format!("--thinking {}", shell_quote(&o.choice.thinking)));
    }
    common_parts.push("--session-dir".into());
    common_parts.push(shell_quote(&sess_dir));
    if via_e {
        common_parts.push(format!("-e {}", shell_quote(&ext)));
    }
    if !extra.is_empty() {
        common_parts.push(extra);
    }
    let common = common_parts.join(" ");

    let role_str = match o.role {
        Role::Boss => "boss",
        Role::Worker => "worker",
    };

    let var = |k: &str| std::env::var(k).ok();
    let env_pairs = [
        ("PATH", var("PATH")),
        ("PERCH_HOME", Some(paths.root.to_string_lossy().into_owned())),
        ("PERCH_ROLE", Some(role_str.to_string())),
        ("PERCH_NAME", Some(o.name.clone())),
        ("PERCH_SESSION", Some(o.name.clone())),
        ("PERCH_IDENTITY", worker_identity.map(|id| id.as_str().to_string())),
        ("PERCH_ROUTINE", (o.role == Role::Worker && o.routine).then(|| "1".to_string())),
        ("PERCH_EXT", Some(ext)),
        ("PERCH_BIN", var("PERCH_BIN")),
        ("PERCH_TMUX_SOCKET", var("PERCH_TMUX_SOCKET")),
        ("PERCH_PI_ARGS", var("PERCH_PI_ARGS")),
        ("PERCH_SCOPE_PROPS", var("PERCH_SCOPE_PROPS")),
        ("PERCH_LATE_MIN", var("PERCH_LATE_MIN")),
        ("PI_CODING_AGENT_DIR", var("PI_CODING_AGENT_DIR")),
    ];
    let exports = env_pairs
        .into_iter()
        .filter_map(|(k, v)| Some(format!("export {k}={}", shell_quote(&v.filter(|s| !s.is_empty())?))))
        .collect::<Vec<_>>()
        .join("\n");

    let start = if let Some(sf) = &o.session_file {
        format!("{common} --session {}", shell_quote(sf))
    } else {
        let prompt_part = match &o.prompt {
            Some(pr) if !pr.is_empty() => format!(" {}", shell_quote(pr)),
            _ => String::new(),
        };
        format!(
            "if ls {}/*.jsonl >/dev/null 2>&1; then\n  {common} --continue\nelse\n  {common} --name {}{prompt_part}\nfi",
            shell_quote(&sess_dir),
            shell_quote(&o.name),
        )
    };

    let start_dir_expanded = expand_home(&o.start_dir).to_string_lossy().into_owned();
    let exit_path = paths.exit_info(&o.name).to_string_lossy().into_owned();
    let run_path = paths.run_script(&o.name).to_string_lossy().into_owned();
    let bash_env = shell_quote(&paths.agent(&o.name).join(BASH_ENV_FILE).to_string_lossy());

    format!(
        "#!/usr/bin/env bash\n\
         # perch {role_str} \"{}\". Run again to resume the same conversation.\n\
         {exports}\n\
         cd {} || cd ~\n\
         # pi gets its own systemd scope. If a command it runs eats the memory, the kernel kills that\n\
         # command and pi carries on (OOMPolicy=continue).\n\
         export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"\n\
         # OOM order: pi and its ext-bridge stay low (100 is the lowest an unprivileged\n\
         # user may set under user@.service); every bash command pi runs raises itself to 1000 through\n\
         # BASH_ENV, so inside the scope the command goes first, never pi.\n\
         echo 100 > /proc/self/oom_score_adj 2>/dev/null\n\
         # (A resume from the shell below inherits our own hook as BASH_ENV: never chain it to itself.)\n\
         [ \"${{BASH_ENV:-}}\" = {bash_env} ] || export PERCH_PREV_BASH_ENV=\"${{BASH_ENV:-}}\"\n\
         export BASH_ENV={bash_env} PERCH_RUN_PID=$$\n\
         # The unit name carries run.sh's pid: a resume in the same second as the killed run\n\
         # would otherwise collide with the old scope (\"already loaded\").\n\
         scope=()\n\
         if command -v systemd-run >/dev/null 2>&1 && systemd-run --user --scope --quiet --collect true >/dev/null 2>&1; then\n\
           unit=\"perch-{}-$(date +%s)-$$.scope\"\n\
           scope=(systemd-run --user --scope --quiet --collect --unit \"$unit\" -p OOMPolicy=continue{props})\n\
           # perch stops this scope (and what pi left running in it) once the worker is ended.\n\
           echo \"$unit\" >> {}\n\
         fi\n\
         {start}\n\
         code=$?\n\
         printf '{{\"code\":%d,\"ts\":%s}}\\n' \"$code\" \"$(date +%s%3N)\" > {}\n\
         # A killed pi can leave the terminal raw; resume types `bash run.sh` + Enter into this shell.\n\
         stty sane 2>/dev/null\n\
         if [ \"${{PERCH_ROUTINE:-}}\" = \"1\" ] && [ \"$code\" = \"0\" ]; then\n\
           exit 0\n\
         fi\n\
         echo\n\
         echo \"[perch] pi exited ($code). Resume: bash {}\"\n\
         exec bash\n",
        o.name,
        shell_quote(&start_dir_expanded),
        o.name,
        shell_quote(&paths.scopes(&o.name).to_string_lossy()),
        shell_quote(&exit_path),
        shell_quote(&run_path),
    )
}

/// Reconstruct launch options for a previously started agent from its old `run.sh` or `status.json`.
pub fn previous_launch(paths: &Paths, name: &str) -> LaunchOptions {
    let s = load_settings(paths);
    let st = read_status(paths, name);
    let old = read_text(&paths.run_script(name)).unwrap_or_default();
    let role = st.as_ref().map(|x| x.role).unwrap_or(if name == BOSS { Role::Boss } else { Role::Worker });
    // A worker resumes on the model it was running, not a changed worker default.
    let choice = if role == Role::Boss {
        s.boss.clone()
    } else if let Some(model) = st.as_ref().and_then(|x| x.model.as_deref()).filter(|m| !m.is_empty()) {
        let thinking = st.as_ref().and_then(|x| x.thinking.clone());
        ModelChoice { model: model.to_string(), thinking: thinking.unwrap_or_else(|| s.worker.thinking.clone()) }
    } else {
        s.worker.clone()
    };
    let capture = |re: &regex::Regex| re.captures(&old).map(|c| c[1].to_string());
    let session_file = capture(crate::re!(r"--session '([^']+)'"))
        .or_else(|| st.as_ref().and_then(|x| x.session_file.clone()).filter(|_| old.is_empty()));
    let start_dir = capture(crate::re!(r"(?m)^cd '([^']*)' \|\| cd ~$")).or_else(|| {
        let content = fs::read_to_string(session_file.as_ref()?).ok()?;
        let first: serde_json::Value = serde_json::from_str(content.lines().next()?).ok()?;
        Some(first.get("cwd")?.as_str()?.to_string())
    });
    let identity = if role == Role::Worker {
        capture(crate::re!(r"(?m)^export PERCH_IDENTITY='([^']+)'$"))
            .and_then(|s| Identity::parse(&s))
            .or_else(|| st.as_ref().and_then(|x| x.identity.clone()))
    } else {
        None
    };
    let routine = role == Role::Worker
        && (capture(crate::re!(r"(?m)^export PERCH_ROUTINE='([^']+)'$")).as_deref() == Some("1")
            || st.as_ref().and_then(|x| x.routine) == Some(true));
    LaunchOptions {
        name: name.to_string(),
        role,
        choice,
        start_dir: start_dir.filter(|d| !d.is_empty()).unwrap_or_else(|| "~".to_string()),
        prompt: None,
        session_file,
        identity,
        routine,
    }
}

/// Rewrite an existing agent's `run.sh` atomically with current settings and `0755` permissions.
/// The BASH_ENV hook next to `run.sh`: makes every bash command of the agent's pi (and what it
/// starts) the first OOM victim, ahead of pi and its bridge.
pub const BASH_ENV_FILE: &str = "bash-env.sh";
const BASH_ENV_HOOK: &str = "# perch: a command run by this agent's pi goes first when memory runs out, never pi.\n\
# Not for pi's own launcher (a bash wrapper started by run.sh itself): pi stays low.\n\
[ \"$PPID\" = \"${PERCH_RUN_PID:-}\" ] || echo 1000 > /proc/self/oom_score_adj 2>/dev/null\n\
if [ -n \"${PERCH_PREV_BASH_ENV:-}\" ] && [ \"$PERCH_PREV_BASH_ENV\" != \"$BASH_ENV\" ] && [ -z \"${_PERCH_BASH_ENV_SOURCING:-}\" ]; then\n\
  _PERCH_BASH_ENV_SOURCING=1\n\
  _perch_prev=\"$PERCH_PREV_BASH_ENV\"\n\
  PERCH_PREV_BASH_ENV=\"\"\n\
  . \"$_perch_prev\"\n\
  PERCH_PREV_BASH_ENV=\"$_perch_prev\"\n\
  unset _perch_prev _PERCH_BASH_ENV_SOURCING\n\
fi\n";

fn write_scripts(paths: &Paths, o: &LaunchOptions) -> io::Result<()> {
    let hook = paths.agent(&o.name).join(BASH_ENV_FILE);
    write_text(&hook, BASH_ENV_HOOK)?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o644))?;
    let path = paths.run_script(&o.name);
    write_text(&path, &run_script(paths, o))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
}

pub fn write_run(paths: &Paths, name: &str) -> io::Result<LaunchOptions> {
    let o = previous_launch(paths, name);
    write_scripts(paths, &o)?;
    Ok(o)
}

/// Write `run.sh` and start it in a detached tmux session named `o.name`.
pub fn launch(paths: &Paths, o: &LaunchOptions) -> LaunchResult {
    if has_session(&o.name) {
        return LaunchResult::err(format!("tmux session \"{}\" already exists", o.name));
    }
    let run_path = paths.run_script(&o.name);
    if let Err(e) = write_scripts(paths, o) {
        return LaunchResult::err(format!("could not write run.sh: {e}"));
    }
    let cwd = expand_home(&o.start_dir).to_string_lossy().into_owned();
    let cmd = format!("bash {}", shell_quote(&run_path.to_string_lossy()));
    let r = new_session(&["-d", "-s", &o.name, "-x", "200", "-y", "50", "-c", &cwd, &cmd]);
    if r.ok {
        LaunchResult::ok(Some(o.name.clone()))
    } else if r.err.is_empty() {
        LaunchResult::err("tmux new-session failed")
    } else {
        LaunchResult::err(r.err)
    }
}

/// Restart a dead or stopped agent in its own conversation (locally or on its remote node).
pub fn resume(paths: &Paths, name: &str) -> LaunchResult {
    if let Some(node) = agent_node(paths, name) {
        return resume_remote(paths, &node, name);
    }
    let st = read_status(paths, name);
    if let Some(ref s) = st
        && is_running(s.pid, s.started) {
            return LaunchResult::err(format!("{name} is running (pid {})", s.pid));
        }
    if st.is_none() && !paths.run_script(name).exists() {
        return LaunchResult::err(format!("no agent named {name}"));
    }
    // An end or stop sent while it was gone was for the old run, not this one.
    drop_stale_controls(paths, name);
    crate::dead::clear_end_intent(paths, name);
    let o = match write_run(paths, name) {
        Ok(o) => o,
        Err(e) => return LaunchResult::err(format!("could not write run.sh: {e}")),
    };
    let session = st
        .as_ref()
        .and_then(|s| s.tmux.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| name.to_string());
    let run_path = paths.run_script(name).to_string_lossy().into_owned();
    let cmd = format!("bash {}", shell_quote(&run_path));
    if has_session(&session) {
        let panes = list_pane_commands(&session).unwrap_or_default();
        if panes.len() != 1 || !is_shell_command(&panes[0]) {
            return LaunchResult::err(format!(
                "tmux session {session} is busy ({}); resume it there by hand: {cmd}",
                panes.join(", ")
            ));
        }
        let target = format!("={session}:");
        tmux(&["send-keys", "-t", &target, "-l", &cmd]);
        tmux(&["send-keys", "-t", &target, "Enter"]);
        return LaunchResult::ok(Some(session));
    }
    let cwd = expand_home(&o.start_dir).to_string_lossy().into_owned();
    let r = new_session(&["-d", "-s", &session, "-x", "200", "-y", "50", "-c", &cwd, &cmd]);
    if r.ok {
        LaunchResult::ok(Some(session))
    } else if r.err.is_empty() {
        LaunchResult::err("tmux new-session failed")
    } else {
        LaunchResult::err(r.err)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpawnRequest {
    pub name: String,
    pub brief: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub node: Option<String>,
    #[serde(default)]
    pub identity: Option<String>,
    /// Explicit worktree/directory write grants (only for broker-backed `none` workers).
    #[serde(default)]
    pub paths: Vec<String>,
    /// Scheduled routine worker: self-ends on `report(finished: true)` and archives immediately.
    #[serde(default)]
    pub routine: bool,
}

/// Resolve the effective identity for a new worker spawn, respecting `settings.force_host_identity`
/// and validating custom profiles against `~/.perch/sandboxes.json`.
pub fn resolve_spawn_identity(
    paths: &Paths,
    settings: &Settings,
    requested: Option<&str>,
) -> Result<Identity, String> {
    let parsed = match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => raw.parse::<Identity>()?,
        None => Identity::none(),
    };
    crate::identity::resolve_profile(paths, &parsed)?;
    if settings.force_host_identity {
        Ok(Identity::host())
    } else {
        Ok(parsed)
    }
}

/// Start a new worker locally or on a remote node; returns the confirmation line for the boss.
pub fn spawn_worker(
    paths: &Paths,
    req: &SpawnRequest,
    available: Option<&[AvailableModel]>,
) -> Result<String, String> {
    let name = req.name.trim();
    if !is_valid_name(name) || name == BOSS {
        return Err("name must be lowercase letters, digits and dashes, and not 'boss'".into());
    }
    if has_session(name) {
        return Err(format!("a tmux session \"{name}\" exists already; pick another name"));
    }
    let req_node = req.node.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let node = match req_node {
        Some(n) => match get_node(paths, n) {
            Some(found) => Some(found),
            None => {
                let names: Vec<String> = load_nodes(paths).into_iter().map(|x| x.name).collect();
                let list = if names.is_empty() { "none".to_string() } else { names.join(", ") };
                return Err(format!("no node \"{n}\". Nodes: {list}"));
            }
        },
        None => None,
    };
    if list_agents(paths).iter().any(|a| a == name)
        || agent_node(paths, name).is_some()
        || paths.run_script(name).exists()
    {
        let on = agent_node(paths, name)
            .map(|n| format!(" (on node {n})"))
            .unwrap_or_default();
        return Err(format!(
            "a worker named \"{name}\" already exists{on}; pick another name (or resume it)"
        ));
    }
    let s = load_settings(paths);
    let identity = resolve_spawn_identity(paths, &s, req.identity.as_deref())?;
    if !req.paths.is_empty() && !identity.is_none() && !s.force_host_identity {
        return Err("workspace path grants are only for `none` workers".into());
    }
    let stored_models = available.is_none().then(|| read_json::<ModelsFile>(&paths.models())).flatten();
    let avail = available.or(stored_models.as_ref().map(|m| m.models.as_slice()));
    let chosen = worker_choice(&s, req.model.as_deref(), req.thinking.as_deref(), avail)?;
    let choice = ModelChoice { model: chosen.model.clone(), thinking: chosen.thinking.clone() };
    let brief = format!("{}\n", req.brief.trim());
    let on = if chosen.model.is_empty() { "pi's default" } else { &chosen.model };
    let short_model = choice.model.rsplit('/').next().filter(|m| !m.is_empty()).unwrap_or("default model");
    let thinking_suffix =
        if choice.thinking.is_empty() { String::new() } else { format!(" · {}", choice.thinking) };
    let how = format!("{short_model}{thinking_suffix}");
    let note_suffix = chosen.note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default();
    let started = |text: String| {
        let line = ChatLine {
            from: "act".into(),
            text,
            worker: Some(name.to_string()),
            ..Default::default()
        };
        let _ = append_chat(paths, line);
    };

    if let Some(node) = node {
        ready_node(paths, &node)?;
        let payload = serde_json::json!({
            "name": name,
            "choice": choice,
            "brief": brief,
            "files": synced_files(paths),
            "identity": identity,
            "paths": req.paths,
            "routine": req.routine,
        });
        let r = remote_op(paths, &node, "launch", Some(&payload), &[])?;
        let _ = write_text(&paths.brief(name), &brief);
        let _ = write_json(&paths.agent_node(name), &AgentNodeRef { node: node.name.clone() });
        let _ = kick(paths, &node.name);
        if !req.routine {
            started(format!("started {name} on {} ({how}, {identity})", node.name));
        }
        let sess = r.get("session").and_then(|v| v.as_str()).unwrap_or(name);
        let rbrief = r.get("brief").and_then(|v| v.as_str()).unwrap_or("?");
        return Ok(format!(
            "Started {name} [{identity}] on node {} (tmux {}:{sess}, brief there: {rbrief}) on {on}{thinking_suffix}.{note_suffix} It will report its plan shortly.",
            node.name, node.name
        ));
    }

    crate::identity::validate_launcher("pi", None)
        .map_err(|e| format!("cannot spawn {name}: {e}"))?;
    let start_dir = if identity.is_none() && s.job_broker {
        let workspace = crate::workspace::Workspace::authorize(paths, &crate::paths::user_home(), name, &req.paths)?;
        workspace.task.to_string_lossy().into_owned()
    } else {
        if !req.paths.is_empty() && !s.force_host_identity {
            return Err("workspace path grants require jobBroker on the launch host".into());
        }
        "~".to_string()
    };
    write_text(&paths.brief(name), &brief).map_err(|e| format!("write brief: {e}"))?;
    let prompt = format!("[boss] Read your brief in {} and start.", paths.brief(name).display());
    let o = LaunchOptions {
        name: name.to_string(),
        role: Role::Worker,
        choice,
        start_dir,
        prompt: Some(prompt),
        session_file: None,
        identity: Some(identity.clone()),
        routine: req.routine,
    };
    let r = launch(paths, &o);
    if !r.ok {
        return Err(r.error.unwrap_or_else(|| "launch failed".to_string()));
    }
    if !req.routine {
        started(format!("started {name} ({how}, {identity})"));
    }
    Ok(format!(
        "Started {name} [{identity}] in tmux session \"{name}\" on {on}{thinking_suffix}.{note_suffix} It will report its plan shortly."
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_missing_inherited_perch_ext_is_not_passed_on() {
        let d = tempfile::tempdir().unwrap();
        let ts = d.path().join("ext/perch.ts");
        std::fs::create_dir_all(ts.parent().unwrap()).unwrap();
        std::fs::write(&ts, "").unwrap();
        let root = std::path::Path::new("/r");
        assert_eq!(super::pick_ext(ts.to_str(), root), ts, "an existing one (mixed mode) is kept");
        assert_eq!(super::pick_ext(Some("/gone/app/ext/perch.ts"), root), PathBuf::from("/r/pi-ext/perch.ts"));
        assert_eq!(super::pick_ext(Some(""), root), PathBuf::from("/r/pi-ext/perch.ts"));
        assert_eq!(super::pick_ext(None, root), PathBuf::from("/r/pi-ext/perch.ts"));
    }

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_run_preserves_worker_model_and_generates_oom_scope() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        write_json(
            &paths.settings(),
            &serde_json::json!({
                "worker": { "model": "anthropic/claude-opus-5-5", "thinking": "medium" },
                "memoryMax": "40%",
                "overrides": { "w1": { "model": "x/old", "thinking": "low" } }
            }),
        )
        .unwrap();
        let st = Status {
            name: "w1".into(),
            role: Role::Worker,
            state: State::Dead,
            headline: "stopped".into(),
            milestones: vec![],
            completed: 0,
            started: 0,
            updated: 0,
            heartbeat: 0,
            pid: 0,
            tmux: None,
            model: Some("anthropic/claude-fable-5-2".into()),
            thinking: Some("xhigh".into()),
            cost: 0.0,
            tokens: 0,
            context: None,
            ctx_tokens: None,
            ctx_window: None,
            ctx_limit: None,
            compacted: None,
            activity: vec![],
            activity_at: 0,
            pending: vec![],
            session_file: None,
            error: None,
            signal: None,
            tool: None,
            caps: None,
            where_dir: None,
            node: None,
            identity: None,
            offline: None,
            routine: None,
            archived: None,
            mail: None,
            background: None,
            subagent_cost: None,
        };
        write_json(&paths.status("w1"), &st).unwrap();
        let o = write_run(&paths, "w1").unwrap();
        assert_eq!(o.choice.model, "anthropic/claude-fable-5-2");
        assert_eq!(o.choice.thinking, "xhigh");
        let script = fs::read_to_string(paths.run_script("w1")).unwrap();
        assert!(script.contains("-p OOMPolicy=continue"));
        assert!(!script.contains("MemoryMax="));
        assert!(script.contains("--model 'anthropic/claude-fable-5-2'"));
        assert!(script.contains("--thinking 'xhigh'"));
        assert!(script.contains("exit.json"));
        // OOM order: pi low, its bash commands raise themselves via the BASH_ENV hook.
        let hook = paths.agent("w1").join(BASH_ENV_FILE);
        assert!(script.contains("echo 100 > /proc/self/oom_score_adj"));
        assert!(script.contains(&format!("BASH_ENV='{}'", hook.display())));
        let h = fs::read_to_string(&hook).unwrap();
        assert!(h.contains("echo 1000 > /proc/self/oom_score_adj"));
        // The hook really applies to `bash -c` (pi's bash tool) and chains a previous BASH_ENV.
        let prev = paths.agent("w1").join("prev-env.sh");
        fs::write(&prev, "export PERCH_PREV_SEEN=1\n").unwrap();
        let out = std::process::Command::new("bash")
            .args(["-c", "echo $(cat /proc/self/oom_score_adj) ${PERCH_PREV_SEEN:-0}"])
            .env("BASH_ENV", &hook)
            .env("PERCH_PREV_BASH_ENV", &prev)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1000 1");
        // A hook chained to itself (resume from the shell run.sh leaves behind) must not recurse.
        let out = std::process::Command::new("bash")
            .args(["-c", "echo ok"])
            .env("BASH_ENV", &hook)
            .env("PERCH_PREV_BASH_ENV", &hook)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    }

    #[test]
    fn identity_kill_switch_run_script_and_resume_roundtrip() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let mut cfg = SandboxConfig::default();
        cfg.profiles.insert("deploy".into(), SandboxProfile::default());
        write_json(&paths.sandboxes(), &cfg).unwrap();

        let mut s = crate::store::default_settings();
        assert_eq!(resolve_spawn_identity(&paths, &s, None).unwrap(), Identity::none());
        assert_eq!(resolve_spawn_identity(&paths, &s, Some("deploy")).unwrap().as_str(), "deploy");
        assert_eq!(resolve_spawn_identity(&paths, &s, Some("host")).unwrap(), Identity::host());
        assert!(resolve_spawn_identity(&paths, &s, Some("bogus")).is_err());

        // Kill switch forces every spawn to Identity::host().
        s.force_host_identity = true;
        assert_eq!(resolve_spawn_identity(&paths, &s, None).unwrap(), Identity::host());
        assert_eq!(resolve_spawn_identity(&paths, &s, Some("deploy")).unwrap(), Identity::host());
        assert!(resolve_spawn_identity(&paths, &s, Some("bogus")).is_err());

        write_json(&paths.settings(), &serde_json::json!({ "forceHostIdentity": true })).unwrap();
        assert!(load_settings(&paths).force_host_identity);

        // Sandboxed worker wraps pi in identity-exec; boss and host stay unsandboxed.
        let mk = |name: &str, role: Role, identity: Option<Identity>| LaunchOptions {
            name: name.into(),
            role,
            choice: ModelChoice::default(),
            start_dir: "~".into(),
            prompt: None,
            session_file: None,
            identity,
            routine: false,
        };
        let deploy_id = Identity::parse("deploy").unwrap();
        let deploy_sh = run_script(&paths, &mk("w-deploy", Role::Worker, Some(deploy_id.clone())));
        assert!(deploy_sh.contains("export PERCH_IDENTITY='deploy'"));
        assert!(deploy_sh.contains("identity-exec 'deploy' --agent 'w-deploy' -- pi"));

        let host_sh = run_script(&paths, &mk("w-host", Role::Worker, Some(Identity::host())));
        assert!(host_sh.contains("export PERCH_IDENTITY='host'"));
        assert!(!host_sh.contains("identity-exec"));

        let boss_sh = run_script(&paths, &mk(BOSS, Role::Boss, Some(deploy_id.clone())));
        assert!(!boss_sh.contains("PERCH_IDENTITY"));
        assert!(!boss_sh.contains("identity-exec"));

        // previous_launch preserves identity from run.sh across resume.
        write_scripts(&paths, &mk("w-deploy", Role::Worker, Some(deploy_id.clone()))).unwrap();
        assert_eq!(previous_launch(&paths, "w-deploy").identity, Some(deploy_id));

        write_scripts(&paths, &mk("w-host", Role::Worker, Some(Identity::host()))).unwrap();
        assert_eq!(previous_launch(&paths, "w-host").identity, Some(Identity::host()));

        write_scripts(&paths, &mk("w-legacy", Role::Worker, None)).unwrap();
        assert_eq!(previous_launch(&paths, "w-legacy").identity, None);
    }

    #[test]
    fn spawn_worker_refuses_existing_local_and_remote_agent_names() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());

        // 1. Existing archived remote worker (node.json + stopped status.json + brief.md):
        // local spawn MUST be refused and must NOT overwrite brief.md or create run.sh.
        write_text(&paths.brief("old-remote"), "original remote brief\n").unwrap();
        write_json(&paths.agent_node("old-remote"), &AgentNodeRef { node: "laptop".into() }).unwrap();
        write_json(
            &paths.status("old-remote"),
            &serde_json::json!({
                "name": "old-remote", "role": "worker", "state": "stopped", "headline": "done",
                "milestones": [], "completed": 0, "started": 1, "updated": 2, "heartbeat": 2,
                "pid": 999999, "cost": 0.0, "tokens": 0, "activity": [], "activityAt": 0, "pending": []
            }),
        )
        .unwrap();
        let req = SpawnRequest {
            name: "old-remote".into(),
            brief: "new local brief".into(),
            model: None,
            thinking: None,
            node: None,
            identity: None,
            paths: vec![],
            routine: false,
        };
        let err = spawn_worker(&paths, &req, None).unwrap_err();
        assert!(err.contains("already exists (on node laptop)"), "unexpected err: {err}");
        assert_eq!(read_text(&paths.brief("old-remote")).as_deref(), Some("original remote brief\n"));
        assert!(!paths.run_script("old-remote").exists());

        // 2. Remote mirror with only node.json (status.json not synced yet): also refused.
        write_json(&paths.agent_node("pending-remote"), &AgentNodeRef { node: "laptop".into() }).unwrap();
        let req2 = SpawnRequest { name: "pending-remote".into(), ..req.clone() };
        let err = spawn_worker(&paths, &req2, None).unwrap_err();
        assert!(err.contains("already exists (on node laptop)"), "unexpected err: {err}");

        // 3. Existing local stopped worker (status.json / run.sh): also refused.
        write_text(&paths.run_script("old-local"), "#!/usr/bin/env bash\n").unwrap();
        let req3 = SpawnRequest { name: "old-local".into(), ..req.clone() };
        let err = spawn_worker(&paths, &req3, None).unwrap_err();
        assert!(err.contains("already exists; pick another name"), "unexpected err: {err}");

        // 4. Remote spawn colliding with an existing local worker: also refused.
        write_json(
            &paths.nodes_file(),
            &serde_json::json!([{ "name": "macos", "target": "user@127.0.0.1", "port": 22 }]),
        )
        .unwrap();
        let req4 = SpawnRequest { name: "old-local".into(), node: Some("macos".into()), ..req };
        let err = spawn_worker(&paths, &req4, None).unwrap_err();
        assert!(err.contains("already exists; pick another name"), "unexpected err: {err}");
    }
}

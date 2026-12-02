//! Declarative `bubblewrap` (`bwrap`) sandbox profiles for Perch workers.
//!
//! Built-in profiles:
//! - `none` (default): sandboxed via `bwrap` with code/build tools and workspace dirs only.
//! - `host`: unsandboxed (for infra/system/deploy workers that need full host access).
//!
//! Users can customize `none` or define additional named profiles (e.g. `deploy`, `work`, `ci`)
//! declaratively in `~/.perch/sandboxes.json`.
//!
//! Inside any sandboxed profile:
//! - `$HOME` starts as an empty `tmpfs`; only whitelisted dev/toolchain paths and the profile's
//!   configured `roBinds` / `rwBinds` are mounted.
//! - `~/.perch` is a read-only whitelisted `tmpfs` (`RULES.md`, `settings.json`, `models.json`,
//!   `install.json`, `app/`, `files/`, `media/`), with ONLY `agents/<own-name>/` rw (minus
//!   kernel-immutable `run.sh`, `bash-env.sh`, `brief.md`) and `agents/boss/inbox/` rw.
//!   `tls/`, `vault/`, `node/`, `approvals/`, `sandboxes.json`, `chat.jsonl`, and sibling
//!   `agents/*` are hidden.
//! - `~/.pi/agent` (and `PI_CODING_AGENT_DIR`) keeps config, extensions, bin, prompts, and skills
//!   read-only, and mounts `sessions/`, `pi-subagents/`, and `auth.json` rw (so `pi` can refresh
//!   expiring OAuth tokens inside the tmpfs parent).
//! - `$XDG_RUNTIME_DIR` starts as an empty `tmpfs`. In default (`jobBroker: false`) mode,
//!   `bus`, `systemd`, `gpu-claims`, and `agent-browser` are mounted along with declared
//!   `runtimeBinds` (and optional `wayland`). In `jobBroker` mode, only `agent-browser` and
//!   declared `runtimeBinds` / optional `wayland` are mounted.
//! - `/etc/ssh/ssh_config.d` is masked with an empty ro `tmpfs` inside the user namespace so
//!   OpenSSH does not abort on root-owned drop-ins mapped to `nobody`.

use crate::fs_util::read_json;
use crate::paths::Paths;
use crate::workspace::{COMPAT_CODE_EXTRAS, DEFAULT_CODE_ROOTS};
use perch_types::{Identity, SandboxConfig, SandboxProfile, BOSS};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Load `~/.perch/sandboxes.json` if present, otherwise return empty defaults.
pub fn load_sandbox_config(paths: &Paths) -> SandboxConfig {
    read_json(&paths.sandboxes()).unwrap_or_default()
}

/// Configured workspace roots under `$HOME` (default: `["projects", "workflows", "work"]`).
pub fn workspace_roots(paths: &Paths) -> Vec<String> {
    let cfg = load_sandbox_config(paths);
    let roots: Vec<String> = cfg
        .workspace_roots
        .into_iter()
        .filter(|r| is_safe_home_rel(r))
        .collect();
    if roots.is_empty() {
        DEFAULT_CODE_ROOTS.iter().map(|s| (*s).to_string()).collect()
    } else {
        roots
    }
}

/// List all valid profile names: built-ins (`none`, `host`) plus user-configured profiles.
pub fn available_profiles(paths: &Paths) -> Vec<String> {
    let mut out = vec!["none".to_string()];
    let cfg = load_sandbox_config(paths);
    for name in cfg.profiles.keys() {
        if name != "none" && name != "host" && Identity::parse(name).is_some() {
            out.push(name.clone());
        }
    }
    out.push("host".to_string());
    out
}

/// Default profile for built-in `none` when not overridden in `sandboxes.json`.
pub fn default_none_profile() -> SandboxProfile {
    let mut rw_binds: Vec<String> = DEFAULT_CODE_ROOTS.iter().map(|s| (*s).to_string()).collect();
    if !rw_binds.iter().any(|r| r == "tmp") {
        rw_binds.push("tmp".into());
    }
    SandboxProfile {
        description: "Default sandbox: code and build tools only".into(),
        ro_binds: Vec::new(),
        rw_binds,
        bins: None,
        skills: None,
        runtime_binds: Vec::new(),
        wayland: false,
        hide_ssh_on_nodes: Some(true),
        hide_ssh: false,
        env: Default::default(),
        unset_env: Vec::new(),
    }
}

/// Default `none` profile respecting `workspaceRoots` from `~/.perch/sandboxes.json`.
pub fn default_none_profile_for(paths: &Paths) -> SandboxProfile {
    let mut profile = default_none_profile();
    let mut rw_binds = workspace_roots(paths);
    if !rw_binds.iter().any(|r| r == "tmp") {
        rw_binds.push("tmp".into());
    }
    profile.rw_binds = rw_binds;
    profile
}

/// Resolve a profile by identity name against `~/.perch/sandboxes.json`.
pub fn resolve_profile(paths: &Paths, id: &Identity) -> Result<SandboxProfile, String> {
    if id.is_host() {
        return Ok(SandboxProfile::default());
    }
    let cfg = load_sandbox_config(paths);
    if let Some(p) = cfg.profiles.get(id.as_str()) {
        return Ok(p.clone());
    }
    if id.is_none() {
        return Ok(default_none_profile_for(paths));
    }
    Err(format!(
        "unknown sandbox profile `{}`; define it in {} (available: {})",
        id.as_str(),
        paths.sandboxes().display(),
        available_profiles(paths).join(", ")
    ))
}

/// Reject absolute paths, traversal (`..`), NULs, or direct overrides of `.perch`/`.pi`.
fn is_safe_home_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    let mut first = true;
    for c in p.components() {
        match c {
            Component::Normal(seg) => {
                if first && matches!(seg.to_str(), Some(".perch" | ".pi")) {
                    return false;
                }
                first = false;
            }
            _ => return false,
        }
    }
    !first
}

fn is_safe_runtime_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    let p = Path::new(rel);
    !p.is_absolute() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Identity staging root (`~/.perch/identities/<id>`).
pub fn identity_root(paths: &Paths, id: &Identity) -> PathBuf {
    paths.root.join("identities").join(id.as_str())
}

const TMP_PREFIX: &str = ".perch-tmp-";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn is_tmp_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| s.starts_with(TMP_PREFIX))
}

fn unique_tmp(dst: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = dst.file_name().and_then(|n| n.to_str()).unwrap_or("entry");
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{TMP_PREFIX}{pid}-{seq}-{base}"))
}

fn replace_atomically(tmp: &Path, dst: &Path) -> io::Result<()> {
    let res = match fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EISDIR | libc::ENOTEMPTY)) => {
            let _ = remove_any(dst);
            fs::rename(tmp, dst)
        }
        Err(e) => Err(e),
    };
    let _ = fs::remove_file(tmp);
    res
}

fn copy_to_new_file(src: &Path, tmp: &Path) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;
    let perms = reader.metadata()?.permissions();
    let mut writer = fs::OpenOptions::new().write(true).create_new(true).open(tmp)?;
    if let Err(e) = io::copy(&mut reader, &mut writer) {
        drop(writer);
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    let _ = writer.set_permissions(perms);
    Ok(())
}

struct IdentityLock(fs::File);

impl IdentityLock {
    fn acquire(path: &Path) -> io::Result<Self> {
        let f = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(f))
    }
}

impl Drop for IdentityLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn mirror_entry(src: &Path, src_parent: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let raw = fs::read_link(src)?;
        let target = if raw.is_absolute() { raw } else { src_parent.join(raw) };
        if let Ok(cur) = fs::read_link(dst)
            && cur == target
        {
            return Ok(());
        }
        let tmp = unique_tmp(dst);
        symlink(&target, &tmp)?;
        return replace_atomically(&tmp, dst);
    }
    if meta.file_type().is_file() {
        if let Ok(dm) = fs::symlink_metadata(dst)
            && dm.file_type().is_file()
            && dm.ino() == meta.ino()
            && dm.dev() == meta.dev()
        {
            return Ok(());
        }
        let tmp = unique_tmp(dst);
        if fs::hard_link(src, &tmp).is_err() {
            copy_to_new_file(src, &tmp)?;
        }
        return replace_atomically(&tmp, dst);
    }
    if meta.file_type().is_dir() {
        if let Ok(cur) = fs::read_link(dst)
            && cur == src
        {
            return Ok(());
        }
        let tmp = unique_tmp(dst);
        symlink(src, &tmp)?;
        return replace_atomically(&tmp, dst);
    }
    Ok(())
}

/// Idempotently prepare `~/.perch/identities/<id>/{bin,skills}` when the profile defines allowlists.
pub fn prepare_identity_dirs(
    paths: &Paths,
    home: &Path,
    pi_dir: &Path,
    id: &Identity,
    profile: &SandboxProfile,
) -> io::Result<()> {
    if !id.is_sandboxed() {
        return Ok(());
    }
    let base = identity_root(paths, id);
    fs::create_dir_all(&base)?;
    let _lock = IdentityLock::acquire(&base.join(".lock"))?;

    if let Some(bins) = &profile.bins {
        let bin_dir = base.join("bin");
        fs::create_dir_all(&bin_dir)?;
        let host_bin = home.join(".local/bin");
        let bin_set: HashSet<&str> = bins.iter().map(String::as_str).collect();
        for entry in fs::read_dir(&bin_dir)?.flatten() {
            let fname = entry.file_name();
            if is_tmp_name(&fname) {
                continue;
            }
            if let Some(n) = fname.to_str()
                && !bin_set.contains(n)
            {
                let _ = remove_any(&entry.path());
            }
        }
        for name in bins {
            if !is_safe_runtime_rel(name) || name.contains('/') {
                continue;
            }
            let dst = bin_dir.join(name);
            let src_host = host_bin.join(name);
            if fs::symlink_metadata(&src_host).is_ok() {
                mirror_entry(&src_host, &host_bin, &dst)?;
            } else {
                let _ = remove_any(&dst);
            }
        }
    }

    if let Some(skills) = &profile.skills {
        let skills_dir = base.join("skills");
        fs::create_dir_all(&skills_dir)?;
        let host_skills = pi_dir.join("skills");
        let skill_set: HashSet<&str> = skills.iter().map(String::as_str).collect();
        for entry in fs::read_dir(&skills_dir)?.flatten() {
            let fname = entry.file_name();
            if is_tmp_name(&fname) {
                continue;
            }
            if let Some(n) = fname.to_str()
                && !skill_set.contains(n)
            {
                let _ = remove_any(&entry.path());
            }
        }
        for name in skills {
            if !is_safe_runtime_rel(name) || name.contains('/') {
                continue;
            }
            let src = host_skills.join(name);
            let dst = skills_dir.join(name);
            if fs::symlink_metadata(&src).is_ok() {
                mirror_entry(&src, &host_skills, &dst)?;
            } else {
                let _ = remove_any(&dst);
            }
        }
    }
    Ok(())
}

fn push_bind(args: &mut Vec<String>, flag: &str, src: &Path, dst: &Path) {
    args.push(flag.into());
    args.push(src.to_string_lossy().into_owned());
    args.push(dst.to_string_lossy().into_owned());
}

fn bind_if_exists(args: &mut Vec<String>, flag: &str, src: &Path, dst: &Path) {
    if src.exists() {
        push_bind(args, flag, src, dst);
    }
}

fn bind_home_rel(args: &mut Vec<String>, flag: &str, home: &Path, rel: &str) {
    let p = home.join(rel);
    bind_if_exists(args, flag, &p, &p);
}

/// Mount `.pi/agent` (or custom `PI_CODING_AGENT_DIR`) with strict ro/rw split.
fn push_pi_agent_mounts(args: &mut Vec<String>, pi_dir: &Path, skills_src: Option<&Path>) {
    if !pi_dir.exists() {
        return;
    }
    args.push("--tmpfs".into());
    args.push(pi_dir.to_string_lossy().into_owned());

    const RO_ENTRIES: &[&str] = &[
        "settings.json",
        "models.json",
        "models-store.json",
        "extensions",
        "AGENTS.md",
        "npm",
        "bin",
        "prompts",
        "provider-key.py",
        "mcp.json",
        "mcp-auth.json",
    ];
    for rel in RO_ENTRIES {
        let p = pi_dir.join(rel);
        bind_if_exists(args, "--ro-bind", &p, &p);
    }

    let skills_dst = pi_dir.join("skills");
    if let Some(src) = skills_src.filter(|p| p.is_dir()) {
        args.push("--tmpfs".into());
        args.push(skills_dst.to_string_lossy().into_owned());
        let mut entries: Vec<_> = fs::read_dir(src)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| !is_tmp_name(&e.file_name()))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(target) = fs::canonicalize(entry.path()) else {
                continue;
            };
            push_bind(args, "--ro-bind", &target, &skills_dst.join(entry.file_name()));
        }
        args.push("--remount-ro".into());
        args.push(skills_dst.to_string_lossy().into_owned());
    } else if skills_dst.exists() {
        push_bind(args, "--ro-bind", &skills_dst, &skills_dst);
    }

    // `auth.json` is rw so `pi` can refresh expiring OAuth tokens;
    // the tmpfs parent lets lockfiles be created without making config files writable.
    const RW_ENTRIES: &[&str] = &["sessions", "pi-subagents", "auth.json"];
    for rel in RW_ENTRIES {
        let p = pi_dir.join(rel);
        bind_if_exists(args, "--bind", &p, &p);
    }
}

/// Mount `.perch` as a read-only whitelisted tmpfs with ONLY own agent dir rw (minus immutable
/// `run.sh`, `bash-env.sh`, `brief.md`) and `agents/boss/inbox` rw.
fn push_perch_mounts(args: &mut Vec<String>, paths: &Paths, agent_name: Option<&str>) {
    let root = &paths.root;
    args.push("--tmpfs".into());
    args.push(root.to_string_lossy().into_owned());

    // Pre-create lazy attachment dirs so files/images attached AFTER worker spawn are visible inside the tmpfs.
    if root.exists() {
        for dir in ["files", "media"] {
            let p = root.join(dir);
            if !p.exists() {
                let _ = fs::create_dir_all(&p);
                #[cfg(unix)]
                {
                    let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
                }
            }
        }
    }
    for rel in ["RULES.md", "settings.json", "models.json", "install.json", "app", "files", "media"] {
        let p = root.join(rel);
        bind_if_exists(args, "--ro-bind", &p, &p);
    }

    if let Some(name) = agent_name.filter(|s| !s.is_empty()) {
        let boss_inbox = paths.inbox(BOSS);
        let _ = fs::create_dir_all(&boss_inbox);
        args.push("--dir".into());
        args.push(paths.agents().to_string_lossy().into_owned());
        args.push("--dir".into());
        args.push(paths.agent(BOSS).to_string_lossy().into_owned());
        if boss_inbox.exists() {
            push_bind(args, "--bind", &boss_inbox, &boss_inbox);
        }

        let own = paths.agent(name);
        if own.exists() {
            push_bind(args, "--bind", &own, &own);
            for immutable in ["run.sh", "bash-env.sh", "brief.md"] {
                let f = own.join(immutable);
                bind_if_exists(args, "--ro-bind", &f, &f);
            }
        }
    }

    args.push("--remount-ro".into());
    args.push(root.to_string_lossy().into_owned());
}

/// True when running on a remote Perch node: explicit `PERCH_NODE` env flag
/// (`node.sh` exports `PERCH_NODE=1` in `<perch>/node/env`) or a node `sshd_config`
/// installed under `<perch>/node/sshd_config`.
pub fn is_node_host(paths: &Paths) -> bool {
    if let Some(v) = std::env::var_os("PERCH_NODE") {
        return !v.is_empty() && v != "0";
    }
    paths.node_dir().join("sshd_config").is_file()
}

fn expand_env_value(val: &str, home: &Path, runtime_dir: Option<&Path>) -> String {
    let mut out = val.replace("$HOME", &home.to_string_lossy());
    if let Some(rt) = runtime_dir {
        out = out.replace("$XDG_RUNTIME_DIR", &rt.to_string_lossy());
    }
    out
}

/// Build the full `bwrap` argument vector for a sandboxed identity profile.
pub fn bwrap_args(
    paths: &Paths,
    home: &Path,
    pi_dir: &Path,
    runtime_dir: Option<&Path>,
    id: &Identity,
    profile: &SandboxProfile,
    agent_name: Option<&str>,
    cmd: &[String],
) -> Vec<String> {
    bwrap_args_mode(
        paths,
        home,
        pi_dir,
        runtime_dir,
        id,
        profile,
        agent_name,
        cmd,
        SandboxMode::Legacy,
        is_node_host(paths),
    )
}

#[derive(Clone, Copy)]
pub(crate) enum SandboxMode<'a> {
    Legacy,
    Broker(&'a Path, Option<&'a crate::workspace::Workspace>),
    Job(&'a crate::jobd::Payload, &'a Path),
}

#[allow(clippy::too_many_arguments)]
fn bwrap_args_mode(
    paths: &Paths,
    home: &Path,
    pi_dir: &Path,
    runtime_dir: Option<&Path>,
    id: &Identity,
    profile: &SandboxProfile,
    agent_name: Option<&str>,
    cmd: &[String],
    mode: SandboxMode<'_>,
    node_host: bool,
) -> Vec<String> {
    let legacy = matches!(mode, SandboxMode::Legacy);
    let mut args: Vec<String> = vec![
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev-bind".into(),
        "/dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--bind".into(),
        "/tmp".into(),
        "/tmp".into(),
        "--die-with-parent".into(),
    ];

    let nix_sock = Path::new("/nix/var/nix/daemon-socket");
    if nix_sock.exists() {
        push_bind(&mut args, "--bind", nix_sock, nix_sock);
    }

    // In unprivileged bwrap user namespaces, root-owned files appear as uid 65534 (nobody).
    // OpenSSH aborts on `Include /etc/ssh/ssh_config.d/*.conf` if drop-ins are not owned by
    // uid 0 or the calling uid. Mask ssh_config.d with an empty ro tmpfs so SSH/git works cleanly.
    let ssh_conf_d = Path::new("/etc/ssh/ssh_config.d");
    if ssh_conf_d.is_dir() {
        args.push("--tmpfs".into());
        args.push(ssh_conf_d.to_string_lossy().into_owned());
        args.push("--remount-ro".into());
        args.push(ssh_conf_d.to_string_lossy().into_owned());
    }

    // /run/user/$UID whitelist: hide host sockets unless explicitly granted by the profile.
    if let Some(rt) = runtime_dir.filter(|p| p.exists()) {
        args.push("--tmpfs".into());
        args.push(rt.to_string_lossy().into_owned());

        for name in ["bus", "systemd", "gpu-claims", "agent-browser"] {
            if legacy || name == "agent-browser" {
                let p = rt.join(name);
                bind_if_exists(&mut args, "--bind", &p, &p);
            }
        }

        if profile.wayland
            && let Ok(rd) = fs::read_dir(rt)
        {
            for entry in rd.flatten() {
                let fname = entry.file_name();
                let s = fname.to_string_lossy();
                if (s.starts_with("sway-ipc.") && s.ends_with(".sock")) || s.starts_with("wayland-") {
                    let p = entry.path();
                    push_bind(&mut args, "--bind", &p, &p);
                }
            }
        }

        for rb in &profile.runtime_binds {
            let to_rel = rb.to.as_deref().unwrap_or(rb.from.as_str());
            if !is_safe_runtime_rel(&rb.from) || !is_safe_runtime_rel(to_rel) {
                continue;
            }
            let src = rt.join(&rb.from);
            let dst = rt.join(to_rel);
            let flag = if rb.ro { "--ro-bind" } else { "--bind" };
            bind_if_exists(&mut args, flag, &src, &dst);
        }
    }

    // $HOME starts as an empty tmpfs; only whitelisted paths are mounted inside it.
    args.push("--tmpfs".into());
    args.push(home.to_string_lossy().into_owned());

    // Common dev/runtime RO mounts.
    for rel in [
        ".agents",
        ".nix-profile",
        ".nix-defexpr",
        ".gitconfig",
        ".config/git",
        ".config/gh",
    ] {
        bind_home_rel(&mut args, "--ro-bind", home, rel);
    }

    let hide_ssh = profile.hide_ssh || (node_host && profile.hide_ssh_on_nodes.unwrap_or(id.is_none()));
    if !hide_ssh {
        bind_home_rel(&mut args, "--ro-bind", home, ".ssh");
    }

    // Common dev/runtime RW mounts.
    for rel in [
        ".local/state/agent-job",
        ".local/state/agent-search",
        ".local/state/gh",
        ".local/state/nix",
        ".local/share/nix",
        ".local/share/uv",
        ".local/share/direnv",
        ".cargo",
        ".rustup",
        ".bun",
        ".npm",
        ".cache",
        ".codegraph",
        ".agent-browser",
    ] {
        if legacy || rel != ".local/state/agent-job" {
            bind_home_rel(&mut args, "--bind", home, rel);
        }
    }

    // Profile-specific RO/RW binds + broker workspace scoping for `none`.
    if id.is_none() && !legacy {
        use crate::workspace::Workspace;
        let workspace = match mode {
            SandboxMode::Broker(_, ws) => ws,
            SandboxMode::Job(payload, _) => payload.workspace.as_ref(),
            SandboxMode::Legacy => None,
        };
        let compat = workspace.is_some_and(|ws| !ws.is_scoped());
        for rel in workspace_roots(paths) {
            bind_home_rel(&mut args, if compat { "--bind" } else { "--ro-bind" }, home, &rel);
        }
        if compat {
            for rel in COMPAT_CODE_EXTRAS {
                bind_home_rel(&mut args, "--bind", home, rel);
            }
        } else if let Some(workspace) = workspace {
            for path in Workspace::directories(workspace) {
                push_bind(&mut args, "--bind", path, path);
            }
        }
        for rel in &profile.ro_binds {
            if is_safe_home_rel(rel) {
                bind_home_rel(&mut args, "--ro-bind", home, rel);
            }
        }
    } else {
        for rel in &profile.ro_binds {
            if is_safe_home_rel(rel) {
                bind_home_rel(&mut args, "--ro-bind", home, rel);
            }
        }
        for rel in &profile.rw_binds {
            if is_safe_home_rel(rel) {
                bind_home_rel(&mut args, "--bind", home, rel);
            }
        }
    }

    // Filtered ~/.local/bin overmount (ro) when profile specifies a bin allowlist; else host ro.
    let id_base = identity_root(paths, id);
    let host_bin = home.join(".local/bin");
    if profile.bins.is_some() {
        let bin_src = id_base.join("bin");
        if bin_src.exists() {
            push_bind(&mut args, "--ro-bind", &bin_src, &host_bin);
        }
    } else if host_bin.exists() {
        push_bind(&mut args, "--ro-bind", &host_bin, &host_bin);
    }

    // Strict .pi/agent (and PI_CODING_AGENT_DIR if distinct).
    let skills_src = profile.skills.is_some().then(|| id_base.join("skills"));
    let default_pi = home.join(".pi/agent");
    push_pi_agent_mounts(&mut args, &default_pi, skills_src.as_deref());
    if pi_dir != default_pi {
        push_pi_agent_mounts(&mut args, pi_dir, skills_src.as_deref());
    }

    // Strict .perch whitelist (must come after $HOME tmpfs so it overlays ~/.perch cleanly,
    // and also works when PERCH_HOME is outside $HOME such as in tests).
    push_perch_mounts(&mut args, paths, agent_name);

    match mode {
        SandboxMode::Broker(socket, workspace) => {
            push_bind(&mut args, "--ro-bind", socket, socket);
            args.extend(["--setenv".into(), "PERCH_JOB_SOCKET".into(), socket.to_string_lossy().into_owned()]);
            if let Some(ws) = workspace {
                args.extend(["--chdir".into(), ws.task.to_string_lossy().into_owned()]);
            }
        }
        SandboxMode::Job(payload, tmp) => {
            args.push("--clearenv".into());
            for (key, value) in &payload.env {
                if !matches!(
                    key.as_str(),
                    "PERCH_NAME"
                        | "PERCH_SESSION"
                        | "PERCH_HOME"
                        | "PERCH_NODE"
                        | "HOME"
                        | "TMPDIR"
                        | "PERCH_JOB_SOCKET"
                        | "PERCH_JOB_CLIENT"
                        | "PERCH_JOB_RUNNER"
                ) {
                    args.extend(["--setenv".into(), key.clone(), value.clone()]);
                }
            }
            for (key, val) in [
                ("HOME", home.to_string_lossy().as_ref()),
                ("PERCH_HOME", paths.root.to_string_lossy().as_ref()),
                ("PERCH_NAME", payload.agent.as_str()),
                ("PERCH_SESSION", payload.agent.as_str()),
                ("TMPDIR", tmp.to_string_lossy().as_ref()),
            ] {
                args.extend(["--setenv".into(), key.into(), val.into()]);
            }
            push_bind(&mut args, "--bind", tmp, tmp);
            args.extend(["--chdir".into(), payload.cwd.clone()]);
        }
        SandboxMode::Legacy => {}
    }

    // Mask the host tmux socket directory last (after /tmp and $HOME workspace binds) so even
    // a TMUX_TMPDIR located inside a workspace root cannot expose the host tmux server socket.
    let euid = unsafe { libc::geteuid() };
    let tmux_sub = format!("tmux-{euid}");
    let mut tmux_dirs = vec![PathBuf::from("/tmp").join(&tmux_sub)];
    if let Some(td) = std::env::var_os("TMUX_TMPDIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(td).join(&tmux_sub);
        if !tmux_dirs.contains(&p) {
            tmux_dirs.push(p);
        }
    }
    for dir in tmux_dirs {
        if dir.is_dir() {
            let s = dir.to_string_lossy().into_owned();
            args.push("--tmpfs".into());
            args.push(s.clone());
            args.push("--remount-ro".into());
            args.push(s);
        }
    }

    // Environment variables inside the sandbox.
    args.push("--unsetenv".into());
    args.push("TMUX".into());
    args.push("--unsetenv".into());
    args.push("TMUX_PANE".into());
    args.push("--setenv".into());
    args.push("PERCH_IDENTITY".into());
    args.push(id.as_str().into());
    for var in &profile.unset_env {
        if is_valid_env_name(var) {
            args.push("--unsetenv".into());
            args.push(var.clone());
        }
    }
    for (k, v) in &profile.env {
        if is_valid_env_name(k) {
            args.push("--setenv".into());
            args.push(k.clone());
            args.push(expand_env_value(v, home, runtime_dir));
        }
    }

    args.push("--".into());
    args.extend(cmd.iter().cloned());
    args
}

/// Find `bwrap` on PATH or standard system locations.
pub fn find_bwrap() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':').filter(|d| !d.is_empty()) {
            let p = Path::new(dir).join("bwrap");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for p in ["/run/current-system/sw/bin/bwrap", "/usr/bin/bwrap", "/bin/bwrap"] {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    None
}

/// Probe whether `bwrap` is installed AND permitted to create an unprivileged user namespace
/// (e.g. returns `None` on Ubuntu 24.04+ runners where AppArmor restricts unprivileged userns).
pub fn bwrap_usable() -> Option<PathBuf> {
    let bwrap = find_bwrap()?;
    let ok = Command::new(&bwrap)
        .args(["--ro-bind", "/", "/", "--", "/bin/sh", "-c", "true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(bwrap)
}

fn is_pi_cmd(cmd: &str) -> bool {
    cmd == "pi" || Path::new(cmd).file_name().and_then(|n| n.to_str()) == Some("pi")
}

/// Verify that a launcher command resolves to a non-empty executable regular file.
pub fn validate_launcher(cmd: &str, search_path: Option<&OsStr>) -> Result<PathBuf, String> {
    let resolved = if cmd.contains('/') {
        PathBuf::from(cmd)
    } else {
        let path_env = match search_path {
            Some(p) => p.to_os_string(),
            None => std::env::var_os("PATH").unwrap_or_default(),
        };
        let mut found = None;
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join(cmd);
            if fs::symlink_metadata(&cand).is_ok() {
                found = Some(cand);
                break;
            }
        }
        found.ok_or_else(|| format!("launcher `{cmd}` not found on PATH"))?
    };
    let meta = fs::metadata(&resolved)
        .map_err(|e| format!("launcher `{}` is unreadable or a broken symlink: {e}", resolved.display()))?;
    if !meta.is_file() {
        return Err(format!("launcher `{}` is not a regular file", resolved.display()));
    }
    if meta.len() == 0 {
        return Err(format!(
            "launcher `{}` is 0 bytes (empty); refusing to start worker",
            resolved.display()
        ));
    }
    if meta.permissions().mode() & 0o111 == 0 {
        return Err(format!("launcher `{}` is not executable", resolved.display()));
    }
    Ok(resolved)
}

fn sandbox_search_path(home: &Path, bin_dir: &Path) -> std::ffi::OsString {
    let host_bin = home.join(".local/bin");
    let raw = std::env::var_os("PATH").unwrap_or_default();
    let mapped: Vec<PathBuf> = std::env::split_paths(&raw)
        .map(|d| if d == host_bin { bin_dir.to_path_buf() } else { d })
        .collect();
    std::env::join_paths(mapped).unwrap_or(raw)
}

/// Exec `cmd` under profile `id` (`bwrap` for sandboxed profiles, direct exec for `host`).
///
/// Updates `PERCH_RUN_PID` to our own PID before `exec("bwrap")` so `pi`'s bash wrapper stays
/// at `oom_score_adj = 100` while bash subshells spawned by `pi` raise themselves to `1000`.
pub fn exec_identity(
    paths: &Paths,
    id: &Identity,
    agent_name: Option<&str>,
    cmd: &[String],
) -> Result<(), String> {
    if cmd.is_empty() {
        return Err("identity-exec: missing command after --".into());
    }
    if !id.is_sandboxed() {
        if is_pi_cmd(&cmd[0]) {
            validate_launcher(&cmd[0], None)?;
        }
        let mut c = Command::new(&cmd[0]);
        c.args(&cmd[1..]).env("PERCH_IDENTITY", id.as_str());
        let err = c.exec();
        return Err(format!("identity-exec ({id}): exec {} failed: {err}", cmd[0]));
    }

    let mut c = sandbox_command(paths, id, agent_name, cmd, SandboxMode::Legacy)?;
    c.env("PERCH_RUN_PID", std::process::id().to_string());
    let err = c.exec();
    Err(format!("identity-exec ({id}): bwrap exec failed: {err}"))
}

pub(crate) fn sandbox_command(
    paths: &Paths,
    id: &Identity,
    agent_name: Option<&str>,
    cmd: &[String],
    mode: SandboxMode<'_>,
) -> Result<Command, String> {
    let profile = resolve_profile(paths, id)?;
    let bwrap = find_bwrap().ok_or_else(|| {
        format!(
            "bwrap (bubblewrap) is required for sandboxed identity `{id}`; install bubblewrap or use identity=host"
        )
    })?;
    let home = crate::paths::user_home();
    let pi_dir = crate::paths::pi_dir();
    prepare_identity_dirs(paths, &home, &pi_dir, id, &profile)
        .map_err(|e| format!("prepare identity dirs for `{id}`: {e}"))?;

    if !matches!(mode, SandboxMode::Job(_, _))
        && let Some(first) = cmd.first()
        && is_pi_cmd(first)
    {
        if profile.bins.is_some() {
            let bin_dir = identity_root(paths, id).join("bin");
            let path_in_sandbox = sandbox_search_path(&home, &bin_dir);
            validate_launcher(first, Some(path_in_sandbox.as_os_str()))?;
        } else {
            validate_launcher(first, None)?;
        }
    }

    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let uid = unsafe { libc::geteuid() };
            let p = PathBuf::from(format!("/run/user/{uid}"));
            p.exists().then_some(p)
        });

    let args = bwrap_args_mode(
        paths,
        &home,
        &pi_dir,
        runtime_dir.as_deref(),
        id,
        &profile,
        agent_name,
        cmd,
        mode,
        is_node_host(paths),
    );
    let mut c = Command::new(&bwrap);
    c.args(&args);
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_util::write_json;
    use perch_types::RuntimeBind;
    use tempfile::tempdir;

    #[test]
    fn resolves_builtins_and_declarative_profiles() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".perch"));
        assert_eq!(available_profiles(&paths), vec!["none", "host"]);
        assert!(resolve_profile(&paths, &Identity::none()).is_ok());
        assert!(resolve_profile(&paths, &Identity::host()).is_ok());
        assert!(resolve_profile(&paths, &Identity::parse("deploy").unwrap()).is_err());

        let mut cfg = SandboxConfig::default();
        cfg.profiles.insert(
            "deploy".into(),
            SandboxProfile {
                description: "Deploy workers".into(),
                ro_binds: vec![".config/deploy".into()],
                rw_binds: vec!["projects".into()],
                bins: Some(vec!["pi".into(), "perch".into(), "deploy-cli".into()]),
                skills: Some(vec!["deploy".into()]),
                runtime_binds: vec![RuntimeBind {
                    from: "approval-broker/deploy".into(),
                    to: Some("approval-broker".into()),
                    ro: false,
                }],
                env: [("APPROVAL_SOCK".into(), "$XDG_RUNTIME_DIR/approval-broker/broker.sock".into())]
                    .into_iter()
                    .collect(),
                unset_env: vec!["APPROVAL_SOCK".into(), "SECRET_TOKEN".into()],
                ..Default::default()
            },
        );
        write_json(&paths.sandboxes(), &cfg).unwrap();

        assert_eq!(available_profiles(&paths), vec!["none", "deploy", "host"]);
        let prof = resolve_profile(&paths, &Identity::parse("deploy").unwrap()).unwrap();
        assert_eq!(prof.bins.as_deref(), Some(&["pi".into(), "perch".into(), "deploy-cli".into()][..]));
    }

    #[test]
    fn bwrap_sandbox_enforces_perch_pi_and_profile_isolation() {
        let Some(bwrap) = bwrap_usable() else {
            eprintln!("skipping bwrap execution test: bwrap unavailable or userns restricted");
            return;
        };
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let perch = home.join(".perch");
        let pi_dir = home.join(".pi/agent");
        let rt = tmp.path().join("run");
        let paths = Paths::new(&perch);

        fs::create_dir_all(home.join(".local/bin")).unwrap();
        fs::create_dir_all(home.join("projects/demo")).unwrap();
        fs::create_dir_all(home.join(".private-vault")).unwrap();
        fs::create_dir_all(perch.join("tls")).unwrap();
        fs::create_dir_all(perch.join("vault")).unwrap();
        fs::create_dir_all(perch.join("node")).unwrap();
        fs::create_dir_all(perch.join("agents/w1")).unwrap();
        fs::create_dir_all(perch.join("agents/other")).unwrap();
        fs::create_dir_all(perch.join("agents/boss/inbox")).unwrap();
        fs::create_dir_all(pi_dir.join("skills/allowed-skill")).unwrap();
        fs::create_dir_all(pi_dir.join("skills/secret-skill")).unwrap();
        fs::create_dir_all(pi_dir.join("sessions")).unwrap();
        fs::create_dir_all(&rt).unwrap();

        fs::write(perch.join("tls/key.pem"), "secret").unwrap();
        fs::write(perch.join("vault/blobs.json"), "secret").unwrap();
        fs::write(perch.join("chat.jsonl"), "secret").unwrap();
        fs::write(perch.join("sandboxes.json"), "{}").unwrap();
        fs::write(perch.join("agents/w1/run.sh"), "#!/bin/sh\n").unwrap();
        fs::write(perch.join("agents/w1/brief.md"), "# brief\n").unwrap();
        fs::write(perch.join("agents/other/brief.md"), "other").unwrap();
        fs::write(home.join(".private-vault/secret.txt"), "top-secret").unwrap();
        fs::write(pi_dir.join("settings.json"), "{}").unwrap();
        fs::write(pi_dir.join("auth.json"), "{}").unwrap();
        fs::write(pi_dir.join("skills/secret-skill/SKILL.md"), "secret").unwrap();
        fs::write(pi_dir.join("skills/allowed-skill/SKILL.md"), "ok").unwrap();
        fs::write(rt.join("unscoped-broker.sock"), "unscoped").unwrap();

        let mut profile = default_none_profile();
        profile.skills = Some(vec!["allowed-skill".into()]);
        prepare_identity_dirs(&paths, &home, &pi_dir, &Identity::none(), &profile).unwrap();

        let script = format!(
            r#"set -eu
for p in "{h}/.private-vault" "{p}/tls" "{p}/vault" "{p}/node" "{p}/chat.jsonl" "{p}/sandboxes.json" "{p}/agents/other" "{pi}/skills/secret-skill" "{rt}/unscoped-broker.sock"; do
  if [ -e "$p" ]; then echo "LEAK:$p"; exit 1; fi
done
test -f "{p}/agents/w1/brief.md"
test -f "{pi}/skills/allowed-skill/SKILL.md"
if echo x >> "{p}/agents/w1/brief.md" 2>/dev/null; then echo "MUTABLE_BRIEF"; exit 1; fi
if echo x >> "{p}/agents/w1/run.sh" 2>/dev/null; then echo "MUTABLE_RUN"; exit 1; fi
echo ok > "{p}/agents/w1/status.json"
echo ok > "{p}/agents/boss/inbox/msg.json"
echo ok > "{pi}/auth.json"
echo ok > "{h}/projects/demo/touched.txt"
if echo x >> "{pi}/settings.json" 2>/dev/null; then echo "MUTABLE_PI_SETTINGS"; exit 1; fi
echo PASS
"#,
            h = home.display(),
            p = perch.display(),
            pi = pi_dir.display(),
            rt = rt.display(),
        );
        let cmd = vec!["sh".into(), "-c".into(), script];
        let args = bwrap_args(&paths, &home, &pi_dir, Some(&rt), &Identity::none(), &profile, Some("w1"), &cmd);
        let out = Command::new(bwrap).args(&args).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "bwrap failed: stdout={stdout} stderr={stderr}");
        assert!(stdout.contains("PASS"), "unexpected stdout={stdout} stderr={stderr}");
    }

    #[test]
    fn custom_profile_binds_runtime_socket_and_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let perch = home.join(".perch");
        let pi_dir = home.join(".pi/agent");
        let rt = tmp.path().join("run");
        let paths = Paths::new(&perch);
        fs::create_dir_all(rt.join("approval-broker/deploy")).unwrap();
        fs::create_dir_all(home.join(".config/deploy")).unwrap();
        fs::create_dir_all(home.join("projects")).unwrap();

        let profile = SandboxProfile {
            ro_binds: vec![".config/deploy".into()],
            rw_binds: vec!["projects".into()],
            runtime_binds: vec![RuntimeBind {
                from: "approval-broker/deploy".into(),
                to: Some("approval-broker".into()),
                ro: false,
            }],
            env: [("APPROVAL_SOCK".into(), "$XDG_RUNTIME_DIR/approval-broker/broker.sock".into())]
                .into_iter()
                .collect(),
            unset_env: vec!["APPROVAL_SOCK".into()],
            ..Default::default()
        };
        let id = Identity::parse("deploy").unwrap();
        let cmd = vec!["true".into()];
        let args = bwrap_args(&paths, &home, &pi_dir, Some(&rt), &id, &profile, Some("w1"), &cmd);

        let has_triple = |a: &str, b: &str, c: &str| args.windows(3).any(|w| w[0] == a && w[1] == b && w[2] == c);
        assert!(has_triple(
            "--bind",
            &rt.join("approval-broker/deploy").to_string_lossy(),
            &rt.join("approval-broker").to_string_lossy(),
        ));
        assert!(has_triple(
            "--ro-bind",
            &home.join(".config/deploy").to_string_lossy(),
            &home.join(".config/deploy").to_string_lossy(),
        ));
        assert!(has_triple(
            "--setenv",
            "APPROVAL_SOCK",
            &rt.join("approval-broker/broker.sock").to_string_lossy(),
        ));
    }

    #[test]
    fn none_hides_ssh_only_on_remote_nodes_by_default() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let perch = home.join(".perch");
        let pi_dir = home.join(".pi/agent");
        let paths = Paths::new(&perch);
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(&perch).unwrap();

        let profile = default_none_profile();
        let ssh_s = home.join(".ssh").to_string_lossy().into_owned();
        let has_ssh = |args: &[String]| args.windows(3).any(|w| w[0] == "--ro-bind" && w[1] == ssh_s && w[2] == ssh_s);
        let cmd = vec!["true".into()];

        let master = bwrap_args_mode(
            &paths,
            &home,
            &pi_dir,
            None,
            &Identity::none(),
            &profile,
            Some("w1"),
            &cmd,
            SandboxMode::Legacy,
            false,
        );
        assert!(has_ssh(&master), "master none should keep ro ~/.ssh");

        let node = bwrap_args_mode(
            &paths,
            &home,
            &pi_dir,
            None,
            &Identity::none(),
            &profile,
            Some("w1"),
            &cmd,
            SandboxMode::Legacy,
            true,
        );
        assert!(!has_ssh(&node), "remote node none must hide ~/.ssh");
    }

    #[test]
    fn prepare_identity_dirs_replaces_regular_bin_atomically() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let perch = home.join(".perch");
        let pi_dir = home.join(".pi/agent");
        let paths = Paths::new(&perch);

        fs::create_dir_all(home.join(".local/bin")).unwrap();
        fs::create_dir_all(pi_dir.join("skills")).unwrap();
        let src_bin = home.join(".local/bin/pi");
        fs::write(&src_bin, "#!/bin/sh\necho v1\n").unwrap();
        fs::set_permissions(&src_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let profile = SandboxProfile {
            bins: Some(vec!["pi".into()]),
            skills: Some(vec![]),
            ..Default::default()
        };
        let id = Identity::none();
        let dst_bin = identity_root(&paths, &id).join("bin/pi");
        prepare_identity_dirs(&paths, &home, &pi_dir, &id, &profile).unwrap();
        assert_eq!(fs::read_to_string(&dst_bin).unwrap(), "#!/bin/sh\necho v1\n");

        // Update source and re-prepare: staged copy updates atomically.
        fs::write(&src_bin, "#!/bin/sh\necho v2\n").unwrap();
        prepare_identity_dirs(&paths, &home, &pi_dir, &id, &profile).unwrap();
        assert_eq!(fs::read_to_string(&dst_bin).unwrap(), "#!/bin/sh\necho v2\n");
    }

    #[test]
    fn validate_launcher_rejects_empty_and_missing_launchers() {
        let tmp = tempdir().unwrap();
        let empty = tmp.path().join("pi");
        fs::write(&empty, b"").unwrap();
        fs::set_permissions(&empty, fs::Permissions::from_mode(0o755)).unwrap();
        let err = validate_launcher("pi", Some(tmp.path().as_os_str())).unwrap_err();
        assert!(err.contains("0 bytes"), "{err}");

        let ok = tmp.path().join("good");
        fs::write(&ok, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&ok, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(validate_launcher("good", Some(tmp.path().as_os_str())).unwrap(), ok);
    }

    #[test]
    fn default_none_profile_honors_workspace_roots_in_legacy_mode() {
        let tmp = tempdir().unwrap();
        let perch = tmp.path().join(".perch");
        let paths = Paths::new(&perch);
        fs::create_dir_all(&perch).unwrap();

        // Absent sandboxes.json -> default workspace roots + tmp.
        let p_default = resolve_profile(&paths, &Identity::none()).unwrap();
        assert_eq!(p_default.rw_binds, vec!["projects", "workflows", "work", "tmp"]);

        // Custom workspaceRoots without profiles.none -> none mounts those roots + tmp.
        fs::write(paths.sandboxes(), r#"{"workspaceRoots":["code","src"]}"#).unwrap();
        let p_roots = resolve_profile(&paths, &Identity::none()).unwrap();
        assert_eq!(p_roots.rw_binds, vec!["code", "src", "tmp"]);

        // Custom other profile only -> built-in none still honors workspaceRoots.
        fs::write(
            paths.sandboxes(),
            r#"{"workspaceRoots":["code"],"profiles":{"research":{"hideSsh":true}}}"#,
        )
        .unwrap();
        let p_other = resolve_profile(&paths, &Identity::none()).unwrap();
        assert_eq!(p_other.rw_binds, vec!["code", "tmp"]);

        // Explicit profiles.none replaces built-in none as documented.
        fs::write(
            paths.sandboxes(),
            r#"{"workspaceRoots":["code"],"profiles":{"none":{"rwBinds":["custom"]}}}"#,
        )
        .unwrap();
        let p_override = resolve_profile(&paths, &Identity::none()).unwrap();
        assert_eq!(p_override.rw_binds, vec!["custom"]);
    }

    #[test]
    fn bwrap_args_unsets_tmux_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let perch = home.join(".perch");
        let pi_dir = home.join(".pi/agent");
        let paths = Paths::new(&perch);
        let profile = default_none_profile();
        let cmd = vec!["true".into()];
        let args = bwrap_args(&paths, &home, &pi_dir, None, &Identity::none(), &profile, Some("w1"), &cmd);
        let has_pair = |a: &str, b: &str| args.windows(2).any(|w| w[0] == a && w[1] == b);
        assert!(has_pair("--unsetenv", "TMUX"));
        assert!(has_pair("--unsetenv", "TMUX_PANE"));
    }
}

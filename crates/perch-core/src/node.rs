//! Nodes: other Linux devices the boss can start workers on over user-level sshd + rsync.
//! Supports multi-arch (`x86_64` / `aarch64`) Rust binary + `pi-ext/perch.ts` deployment.

use crate::fs_util::{now_ms, read_json, write_json, write_text};
use crate::launch::LaunchResult;
use crate::paths::Paths;
use crate::store::is_valid_name;
use perch_types::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn node_home(n: &Node) -> &str {
    n.home.as_deref().filter(|s| !s.is_empty()).unwrap_or(".perch")
}

pub fn load_nodes(paths: &Paths) -> Vec<Node> {
    read_json::<Vec<Node>>(&paths.nodes_file())
        .unwrap_or_default()
        .into_iter()
        .filter(|n| is_valid_name(&n.name) && !n.target.is_empty())
        .collect()
}

pub fn save_nodes(paths: &Paths, ns: &[Node]) -> io::Result<()> {
    write_json(&paths.nodes_file(), &ns)
}

pub fn get_node(paths: &Paths, name: &str) -> Option<Node> {
    load_nodes(paths).into_iter().find(|n| n.name == name)
}

pub fn key_file(paths: &Paths) -> PathBuf {
    paths.node_dir().join("id_ed25519")
}

pub fn known_hosts(paths: &Paths) -> PathBuf {
    paths.node_dir().join("known_hosts")
}

pub fn host_alias(name: &str) -> String {
    format!("perch-node-{name}")
}

/// The boss's node key public half, generated on first use (ed25519, dir `0700`, key `0600`).
pub fn node_key(paths: &Paths) -> Result<String, String> {
    let dir = paths.node_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("node dir: {e}"))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod node dir: {e}"))?;
    let key = key_file(paths);
    if !key.exists() {
        let out = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "perch-boss", "-f"])
            .arg(&key)
            .output()
            .map_err(|e| format!("ssh-keygen: {e}"))?;
        if !out.status.success() {
            return Err(format!("ssh-keygen: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod node key: {e}"))?;
    let pub_path = PathBuf::from(format!("{}.pub", key.display()));
    fs::read_to_string(&pub_path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("read pubkey: {e}"))
}

/// Hardened SSH options for a node: only the node key, pinned host key, no user ssh config,
/// no agent/X11/port forwarding, ControlMaster multiplexing.
pub fn ssh_opts(paths: &Paths, n: &Node) -> Vec<String> {
    let key = key_file(paths).to_string_lossy().into_owned();
    let kh = known_hosts(paths).to_string_lossy().into_owned();
    let cm = paths.node_dir().join("cm-%C").to_string_lossy().into_owned();
    let alias = host_alias(&n.name);
    let mut out = vec!["-F".into(), "/dev/null".into(), "-i".into(), key, "-p".into(), n.port.to_string()];
    let pairs: &[(&str, &str)] = &[
        ("BatchMode", "yes"),
        ("IdentitiesOnly", "yes"),
        ("IdentityAgent", "none"),
        ("PasswordAuthentication", "no"),
        ("KbdInteractiveAuthentication", "no"),
        ("ConnectTimeout", "3"),
        ("StrictHostKeyChecking", "yes"),
        ("UserKnownHostsFile", &kh),
        ("GlobalKnownHostsFile", "/dev/null"),
        ("HostKeyAlias", &alias),
        ("ControlMaster", "auto"),
        ("ControlPath", &cm),
        ("ControlPersist", "60"),
        ("ServerAliveInterval", "5"),
        ("ServerAliveCountMax", "2"),
        ("ForwardAgent", "no"),
        ("ForwardX11", "no"),
        ("ClearAllForwardings", "yes"),
        ("LogLevel", "ERROR"),
    ];
    for (k, v) in pairs {
        out.extend(["-o".into(), format!("{k}={v}")]);
    }
    out
}

/// Remote command line run through the node's `<home>/node/exec` wrapper.
pub fn remote_cmd(n: &Node, args: &[&str]) -> String {
    let exec = format!("{}/node/exec", node_home(n));
    let parts: Vec<String> = [exec.as_str()].iter().chain(args).map(|a| shell_quote(a)).collect();
    parts.join(" ")
}

/// `perch remote <op> [args...]` on the node.
pub fn perch_cmd(n: &Node, op: &str, args: &[&str]) -> String {
    let bin = format!("{}/app/perch", node_home(n));
    let full: Vec<&str> = [bin.as_str(), "remote", op].iter().chain(args).copied().collect();
    remote_cmd(n, &full)
}

pub fn state_text(node: &str, state: NodeState) -> String {
    let desc = match state {
        NodeState::On => "is on",
        NodeState::Off => "is off",
        NodeState::Unreachable => "is unreachable",
        NodeState::NotAllowed => "refuses the boss's key",
        NodeState::HostKeyChanged => "has a different host key",
        NodeState::Error => "has a perch error",
    };
    format!("node {node} {desc}")
}

/// Classify a failed SSH invocation into a `NodeState` and human reason.
pub fn classify_ssh_error(code: Option<i32>, err: &str) -> (NodeState, String) {
    let lower = err.to_ascii_lowercase();
    let line = err
        .lines()
        .find(|l| !l.trim().is_empty() && !l.starts_with("@@@"))
        .unwrap_or(err.trim());
    if lower.contains("host key verification failed")
        || lower.contains("host identification has changed")
        || (lower.contains("host key for ") && lower.contains(" has changed"))
        || (lower.contains("no ") && lower.contains(" host key is known"))
    {
        return (
            NodeState::HostKeyChanged,
            "its host key does not match the pinned one (re-add it with perch node add only if the device was really reinstalled)".to_string(),
        );
    }
    if lower.contains("connection refused") {
        return (NodeState::Off, "connection refused: perch-node is off there".to_string());
    }
    if lower.contains("permission denied") {
        return (NodeState::NotAllowed, "the node refused the boss's key".to_string());
    }
    let unreachable = code == Some(255) || code.is_none();
    let why: String = line.chars().take(if unreachable { 200 } else { 300 }).collect();
    match (unreachable, why.is_empty()) {
        (true, true) => (NodeState::Unreachable, "no answer".to_string()),
        (true, false) => (NodeState::Unreachable, why),
        (false, true) => (NodeState::Error, format!("exit {}", code.unwrap_or(-1))),
        (false, false) => (NodeState::Error, why),
    }
}

#[derive(Debug, Clone)]
pub struct Ran {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
}

impl From<io::Result<std::process::Output>> for Ran {
    fn from(r: io::Result<std::process::Output>) -> Self {
        match r {
            Ok(o) => Ran {
                code: o.status.code(),
                out: String::from_utf8_lossy(&o.stdout).into_owned(),
                err: String::from_utf8_lossy(&o.stderr).into_owned(),
            },
            Err(e) => Ran { code: None, out: String::new(), err: e.to_string() },
        }
    }
}

/// Synchronously run a command over SSH on `n` (with optional stdin).
pub fn ssh_sync(paths: &Paths, n: &Node, cmd: &str, input: Option<&str>) -> Ran {
    let run = || {
        let mut child = Command::new("ssh")
            .args(ssh_opts(paths, n))
            .args([&n.target, "--", cmd])
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
            let _ = stdin.write_all(data.as_bytes());
        }
        child.wait_with_output()
    };
    run().into()
}

/// rsync `-e` and `--rsync-path` flags for a node.
pub fn rsync_via(paths: &Paths, n: &Node) -> Vec<String> {
    let quote = |a: String| {
        if a.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"') { shell_quote(&a) } else { a }
    };
    let ssh: Vec<String> = ["ssh".to_string()].into_iter().chain(ssh_opts(paths, n)).map(quote).collect();
    vec!["-e".into(), ssh.join(" "), format!("--rsync-path={}", remote_cmd(n, &["rsync"]))]
}

/// Architecture this binary runs as (`x86_64`, `aarch64`), the names `uname -m` uses on Linux.
pub fn host_arch() -> String {
    // The binary's own architecture: what a node runs is what it was built for (`uname -m` would
    // say the same on real hardware, but not under qemu-user, and costs a process per call).
    std::env::consts::ARCH.to_string()
}

/// Active deployed Nix tree (`$PERCH_RUST_STATE/current`, default `~/.local/state/perch-rust/current`)
/// when `exe` lives inside `/nix/store/`. Prevents a long-lived unreloaded boss `ext-bridge` from
/// pinning new workers or downgrading remote nodes to a pre-deploy store path.
pub(crate) fn deployed_current_root_for(exe: &Path, state_dir: &Path) -> Option<PathBuf> {
    if !exe.starts_with("/nix/store/") {
        return None;
    }
    let cur = state_dir.join("current");
    if cur.join("pi-ext/perch.ts").is_file() && cur.join("bin/perch").is_file() {
        Some(cur)
    } else {
        None
    }
}

pub fn deployed_current_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let state = std::env::var_os("PERCH_RUST_STATE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::user_home().join(".local/state/perch-rust"));
    deployed_current_root_for(&exe, &state)
}

/// Locate the perch app root directory (contains `pi-ext/perch.ts` and/or `bin/perch-<arch>`).
pub fn app_root() -> PathBuf {
    // The running binary's own deploy tree first (`<root>/bin/perch` or `<root>/perch` next to
    // `pi-ext/`): PERCH_EXT is inherited from run.sh, and every agent started by the TS app has it
    // pointing at the TS extension (`~/.perch/app/ext/perch.ts`), which is no Rust root.
    // For Nix store binaries, follow the live `current` symlink (canonicalized so `version_key`
    // invalidates whenever `current` switches) so an unreloaded boss never downgrades remote nodes.
    if let Some(cur) = deployed_current_root() {
        return fs::canonicalize(&cur).unwrap_or(cur);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        if dir.join("pi-ext/perch.ts").exists() {
            return dir.to_path_buf();
        }
        if let Some(parent) = dir.parent()
            && parent.join("pi-ext/perch.ts").exists()
        {
            return parent.to_path_buf();
        }
    }
    // A build in target/ (development, tests): the shim's checkout.
    if let Ok(ext) = std::env::var("PERCH_EXT")
        && !ext.is_empty()
        && let Some(parent) = Path::new(&ext).parent().and_then(|p| p.parent())
    {
        return parent.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolve the perch binary for `arch` (`bin/perch-<arch>` in `root`, else `perch` in `root`,
/// else current executable when `arch == host_arch()`).
pub fn arch_binary(root: &Path, arch: &str) -> Option<PathBuf> {
    let per_arch = root.join("bin").join(format!("perch-{arch}"));
    if per_arch.is_file() {
        return Some(per_arch);
    }
    if arch != host_arch() {
        return None;
    }
    let direct = root.join("perch");
    if direct.is_file() {
        return Some(direct);
    }
    std::env::current_exe().ok().filter(|exe| exe.is_file())
}

/// Content hash of the deployed binary (for `arch`) + `pi-ext/perch.ts`, 16 lowercase hex chars.
/// Memoized per process by the files' size and mtime: the dashboard asks every 2 s per node and the
/// binary is large (TS hashed a few small .ts files; a debug `perch` is ~170 MB, 3 s to hash).
pub fn app_version(root: Option<&Path>, arch: Option<&str>) -> String {
    app_version_cached(None, root, arch)
}

/// [`app_version`], also cached in `cache` (a file) across one-shot processes such as the node's
/// `perch remote sync`, keyed by the hashed files' paths, sizes and mtimes (rsync -t keeps mtimes).
pub fn app_version_cached(cache: Option<&Path>, root: Option<&Path>, arch: Option<&str>) -> String {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static MEMO: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    let root_buf;
    let root = match root {
        Some(r) => r,
        None => {
            root_buf = app_root();
            &root_buf
        }
    };
    let arch_owned;
    let arch = match arch {
        Some(a) => a,
        None => {
            arch_owned = host_arch();
            &arch_owned
        }
    };
    let key = version_key(root, arch);
    if let Some(v) = MEMO.lock().unwrap().as_ref().and_then(|m| m.get(&key)) {
        return v.clone();
    }
    if let Some(v) = cache
        .and_then(|c| fs::read_to_string(c).ok())
        .and_then(|t| t.strip_prefix(&format!("{key}\n")).map(|v| v.trim().to_string()))
        .filter(|v| v.len() == 16)
    {
        MEMO.lock().unwrap().get_or_insert_with(HashMap::new).insert(key, v.clone());
        return v;
    }
    let v = app_version_uncached(root, arch);
    if let Some(c) = cache {
        let _ = write_text(c, &format!("{key}\n{v}\n"));
    }
    MEMO.lock().unwrap().get_or_insert_with(HashMap::new).insert(key, v.clone());
    v
}

/// What [`app_version_cached`] keys on: arch, and path, size and mtime of the hashed files.
fn version_key(root: &Path, arch: &str) -> String {
    let stamp = |p: Option<PathBuf>| {
        let Some(p) = p else { return "-".to_string() };
        match fs::metadata(&p) {
            Ok(m) => {
                use std::os::unix::fs::MetadataExt;
                format!("{}:{}:{}.{}", p.display(), m.len(), m.mtime(), m.mtime_nsec())
            }
            Err(_) => format!("{}:-", p.display()),
        }
    };
    format!(
        "{arch}|{}|{}",
        stamp(arch_binary(root, arch)),
        stamp(Some(root.join("pi-ext/perch.ts")))
    )
}

fn app_version_uncached(root: &Path, arch: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("arch:{arch}\0"));
    let bin = arch_binary(root, arch).and_then(|b| fs::read(b).ok());
    let ext = fs::read(root.join("pi-ext/perch.ts")).ok();
    for (label, bytes) in [(&b"perch"[..], bin), (b"pi-ext/perch.ts", ext)] {
        if let Some(bytes) = bytes {
            hasher.update(label);
            hasher.update(b"\0");
            hasher.update(&bytes);
            hasher.update(b"\0");
        }
    }
    let digest = crate::fs_util::to_hex(&hasher.finalize());
    digest[..16].to_string()
}

/// Build timestamp (Unix seconds) of the app tree at `root`: `<root>/BUILD_TS`, written by the
/// deploy build and pushed to a node next to its binary. 0 without the file (a build in
/// `target/`, a node that never got one): such a tree never replaces a stamped one.
pub fn app_build_ts(root: Option<&Path>) -> u64 {
    let root_buf;
    let root = match root {
        Some(r) => r,
        None => {
            root_buf = app_root();
            &root_buf
        }
    };
    fs::read_to_string(root.join("BUILD_TS"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeCheck {
    UpToDate,
    Upgrade,
    Downgrade { local_ts: u64, remote_ts: u64 },
}

pub fn allow_node_downgrade() -> bool {
    std::env::var("PERCH_ALLOW_NODE_DOWNGRADE")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Decide whether `ready_node` / node sync may push our app tree to a node.
/// Refuses downgrading a node whose `remote_ts` is strictly newer than `local_ts`
/// (unless `allow_downgrade` is true). Upgrades nodes without a stamp (`remote_ts == 0`) and
/// allows same-timestamp rebuilds (`local_ts == remote_ts`).
pub fn check_node_upgrade(
    local_version: &str,
    local_ts: u64,
    remote_version: Option<&str>,
    remote_ts: u64,
    allow_downgrade: bool,
) -> UpgradeCheck {
    if remote_version == Some(local_version) {
        return UpgradeCheck::UpToDate;
    }
    if !allow_downgrade && remote_ts > 0 && local_ts < remote_ts {
        return UpgradeCheck::Downgrade { local_ts, remote_ts };
    }
    UpgradeCheck::Upgrade
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub home: String,
    pub host: String,
    pub version: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default, rename = "buildTs")]
    pub build_ts: u64,
}

/// Push the matching architecture binary (`perch`), its `BUILD_TS` and `pi-ext/perch.ts` to
/// `<nodeHome>/app/`. The stamp goes first: a node never reports an old stamp for a new binary.
pub fn push_app_sync(paths: &Paths, n: &Node, arch: &str) -> Ran {
    let root = app_root();
    let Some(bin) = arch_binary(&root, arch) else {
        return Ran {
            code: Some(1),
            out: String::new(),
            err: format!(
                "no perch binary available for arch {arch} (expected {}/bin/perch-{arch})",
                root.display()
            ),
        };
    };
    let mk = ssh_sync(
        paths,
        n,
        &remote_cmd(n, &["mkdir", "-p", &format!("{}/app/pi-ext", node_home(n))]),
        None,
    );
    if mk.code != Some(0) {
        return mk;
    }

    let via = rsync_via(paths, n);
    let rsync = |chmod: &str, src: &Path, dest: &str| -> Ran {
        let dest = format!("{}:{}/app/{dest}", n.target, node_home(n));
        let mut cmd = Command::new("rsync");
        cmd.args(["-t", "--no-links", chmod]).args(&via).arg(src).arg(dest);
        cmd.output().into()
    };
    let stamp = root.join("BUILD_TS");
    if stamp.is_file() {
        let r = rsync("--chmod=Fu=rw,Fgo=", &stamp, "BUILD_TS");
        if r.code != Some(0) {
            return r;
        }
    }
    let r_bin = rsync("--chmod=Fu=rwx,Fgo=", &bin, "perch");
    let ext = root.join("pi-ext/perch.ts");
    if r_bin.code != Some(0) || !ext.is_file() {
        return r_bin;
    }
    rsync("--chmod=Fu=rw,Fgo=", &ext, "pi-ext/perch.ts")
}

/// Ensure a node is reachable and runs the matching arch binary & version, pushing if needed.
pub fn ready_node(paths: &Paths, n: &Node) -> Result<Hello, String> {
    let ask = || ssh_sync(paths, n, &perch_cmd(n, "hello", &[]), None);
    let mut r = ask();
    if r.code == Some(255) || r.code.is_none() {
        let (st, why) = classify_ssh_error(r.code, &r.err);
        return Err(format!("{}: {why}", state_text(&n.name, st)));
    }
    let mut hello: Option<Hello> = serde_json::from_str(&r.out).ok().filter(|_| r.code == Some(0));
    let arch = match hello.as_ref().map(|h| h.arch.as_str()).filter(|a| !a.is_empty()) {
        Some(a) => a.to_string(),
        None => {
            let u = ssh_sync(paths, n, &remote_cmd(n, &["uname", "-m"]), None);
            if u.code == Some(0) && !u.out.trim().is_empty() {
                u.out.trim().to_string()
            } else {
                host_arch()
            }
        }
    };
    let expected = app_version(None, Some(&arch));
    let local_ts = app_build_ts(None);
    let remote_version = hello.as_ref().map(|h| h.version.as_str());
    let remote_ts = hello.as_ref().map(|h| h.build_ts).unwrap_or(0);
    match check_node_upgrade(&expected, local_ts, remote_version, remote_ts, allow_node_downgrade()) {
        UpgradeCheck::UpToDate => {}
        UpgradeCheck::Downgrade { local_ts, remote_ts } => {
            return Err(format!(
                "node {}: refusing to downgrade .perch/app/perch (node buildTs={remote_ts}, local buildTs={local_ts}); reload/update perch or set PERCH_ALLOW_NODE_DOWNGRADE=1 to override",
                n.name
            ));
        }
        UpgradeCheck::Upgrade => {
            let pushed = push_app_sync(paths, n, &arch);
            if pushed.code != Some(0) {
                return Err(format!(
                    "node {}: could not copy perch there: {}",
                    n.name,
                    pushed.err.trim().chars().take(300).collect::<String>()
                ));
            }
            r = ask();
            hello = serde_json::from_str(&r.out).ok();
            if hello.is_none() {
                return Err(format!("node {}: perch does not run there: {}", n.name, ran_msg(&r)));
            }
        }
    }
    Ok(hello.unwrap())
}

/// Run a `perch remote <op>` RPC that replies JSON `{ok, error?, ...}`.
pub fn remote_op(
    paths: &Paths,
    n: &Node,
    op: &str,
    input: Option<&serde_json::Value>,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    let payload = input.map(|v| serde_json::to_string(v).unwrap_or_default());
    let r = ssh_sync(paths, n, &perch_cmd(n, op, args), payload.as_deref());
    if r.code == Some(255) || r.code.is_none() {
        let (st, why) = classify_ssh_error(r.code, &r.err);
        return Err(format!("{}: {why}", state_text(&n.name, st)));
    }
    let res: serde_json::Value =
        serde_json::from_str(&r.out).map_err(|_| format!("node {}: {}", n.name, ran_msg(&r)))?;
    if res.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let err = res.get("error").and_then(|v| v.as_str()).map(ToString::to_string);
        return Err(err.unwrap_or_else(|| format!("node {}: {op} failed", n.name)));
    }
    Ok(res)
}

/// stderr, else stdout, trimmed to 300 characters.
fn ran_msg(r: &Ran) -> String {
    let msg = if r.err.trim().is_empty() { r.out.trim() } else { r.err.trim() };
    msg.chars().take(300).collect()
}

/// Synced config files copied to nodes: `settings`, `guidance`, `models`, `rules`.
fn synced_paths(paths: &Paths) -> [(&'static str, PathBuf); 4] {
    [
        ("settings", paths.settings()),
        ("guidance", paths.guidance()),
        ("models", paths.models()),
        ("rules", paths.rules()),
    ]
}

pub fn synced_files(paths: &Paths) -> BTreeMap<String, String> {
    synced_paths(paths)
        .into_iter()
        .filter_map(|(k, path)| Some((k.to_string(), fs::read_to_string(path).ok()?)))
        .collect()
}

pub fn write_synced_files(paths: &Paths, files: &BTreeMap<String, String>) {
    for (k, dst) in synced_paths(paths) {
        if let Some(v) = files.get(k) {
            let _ = write_text(&dst, v);
        }
    }
}

/// Ask perch-web to sync a node immediately.
pub fn kick(paths: &Paths, node: &str) -> io::Result<()> {
    write_text(&paths.node_dir().join(format!("{node}.kick")), &now_ms().to_string())
}

/// Split `"<node>:<session>"` into `(Node, session)`.
pub fn split_target(paths: &Paths, target: &str) -> Option<(Node, String)> {
    let idx = target.find(':')?;
    if idx == 0 {
        return None;
    }
    let session = &target[idx + 1..];
    if session.is_empty() || session.bytes().any(|b| b < 0x20 || b == b':') {
        return None;
    }
    Some((get_node(paths, &target[..idx])?, session.to_string()))
}

pub fn resume_remote(paths: &Paths, node_name: &str, name: &str) -> LaunchResult {
    let Some(n) = get_node(paths, node_name) else {
        let why = format!("{name} runs on node {node_name}, which is no longer in nodes.json");
        return LaunchResult::err(why);
    };
    // Clear any host-side end intent from an earlier `end(close_tmux: true)` so a delayed
    // tmux kill in another process (e.g. boss) cannot kill the newly resumed remote session.
    crate::dead::clear_end_intent(paths, name);
    let res = ready_node(paths, &n).and_then(|_| remote_op(paths, &n, "resume", None, &[name]));
    match res {
        Ok(res) => {
            let _ = kick(paths, &n.name);
            let sess = res.get("session").and_then(|v| v.as_str()).unwrap_or(name);
            LaunchResult::ok(Some(format!("{}:{sess}", n.name)))
        }
        Err(e) => LaunchResult::err(e),
    }
}

/// Close an agent's tmux session, locally or (`"<node>:<session>"`) on its node.
pub fn kill_remote_or_local_session<F>(paths: &Paths, tmux_name: &str, local: F)
where
    F: FnOnce(&str),
{
    if let Some((node, session)) = split_target(paths, tmux_name) {
        let _ = remote_op(paths, &node, "kill", None, &[&session]);
    } else {
        local(tmux_name);
    }
}

/// One line per configured node for the boss's system prompt.
pub fn node_lines(paths: &Paths) -> String {
    let ns = load_nodes(paths);
    if ns.is_empty() {
        return String::new();
    }
    let now = now_ms();
    ns.into_iter()
        .map(|n| {
            let live = read_json::<NodeLive>(&paths.node_live(&n.name));
            let st = match live {
                None => "not seen yet".to_string(),
                Some(l) if now.saturating_sub(l.at) > 120_000 && l.state == NodeState::On => {
                    "on (not checked lately)".to_string()
                }
                Some(l) => l.state.as_str().to_string(),
            };
            let note = n.note.as_deref().filter(|s| !s.is_empty()).map(|s| format!(". {s}"));
            let note = note.unwrap_or_default();
            format!("- {} ({}): {st}{note}", n.name, n.target)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn classify_ssh_errors_matches_reference() {
        assert_eq!(
            classify_ssh_error(Some(255), "Host key verification failed.\n").0,
            NodeState::HostKeyChanged
        );
        assert_eq!(
            classify_ssh_error(Some(255), "ssh: connect to host x port 22: Connection refused").0,
            NodeState::Off
        );
        assert_eq!(
            classify_ssh_error(Some(255), "user@host: Permission denied (publickey).").0,
            NodeState::NotAllowed
        );
        assert_eq!(
            classify_ssh_error(Some(255), "Connection timed out").0,
            NodeState::Unreachable
        );
        assert_eq!(
            classify_ssh_error(Some(1), "boom").0,
            NodeState::Error
        );
    }

    #[test]
    fn ssh_opts_are_hardened() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let n = Node {
            name: "laptop".into(),
            target: "alice@100.64.0.2".into(),
            port: 2222,
            home: None,
            note: None,
        };
        let opts = ssh_opts(&paths, &n);
        assert!(opts.contains(&"-F".to_string()) && opts.contains(&"/dev/null".to_string()));
        assert!(opts.contains(&"BatchMode=yes".to_string()));
        assert!(opts.contains(&"IdentitiesOnly=yes".to_string()));
        assert!(opts.contains(&"IdentityAgent=none".to_string()));
        assert!(opts.contains(&"StrictHostKeyChecking=yes".to_string()));
        assert!(opts.contains(&"HostKeyAlias=perch-node-laptop".to_string()));
        assert!(opts.contains(&"ForwardAgent=no".to_string()));
        assert!(opts.contains(&"ClearAllForwardings=yes".to_string()));
    }

    #[test]
    fn app_version_differs_by_arch_and_content() {
        let tmp = tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("bin")).unwrap();
        fs::create_dir_all(tmp.path().join("pi-ext")).unwrap();
        fs::write(tmp.path().join("bin/perch-x86_64"), b"elf-x64").unwrap();
        fs::write(tmp.path().join("bin/perch-aarch64"), b"elf-arm64").unwrap();
        fs::write(tmp.path().join("pi-ext/perch.ts"), b"export default () => {};").unwrap();
        let v_x64 = app_version(Some(tmp.path()), Some("x86_64"));
        let v_arm = app_version(Some(tmp.path()), Some("aarch64"));
        assert_eq!(v_x64.len(), 16);
        assert_ne!(v_x64, v_arm);
    }

    #[test]
    fn app_version_cache_follows_size_and_mtime() {
        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("bin/perch-x86_64");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"elf-one").unwrap();
        let cache = tmp.path().join("node/version.cache");
        let v1 = app_version_cached(Some(&cache), Some(tmp.path()), Some("x86_64"));
        assert_eq!(v1, app_version_uncached(tmp.path(), "x86_64"));
        let text = fs::read_to_string(&cache).unwrap();
        assert!(text.ends_with(&format!("\n{v1}\n")), "{text}");
        // Another process finds the value in the cache file and does not hash (a fresh root, so
        // this process has not memoized it: the planted value comes back).
        let fresh = tempdir().unwrap();
        let fbin = fresh.path().join("bin/perch-x86_64");
        fs::create_dir_all(fbin.parent().unwrap()).unwrap();
        fs::write(&fbin, b"elf-fresh").unwrap();
        let fcache = fresh.path().join("version.cache");
        fs::write(&fcache, format!("{}\n0123456789abcdef\n", version_key(fresh.path(), "x86_64"))).unwrap();
        assert_eq!(app_version_cached(Some(&fcache), Some(fresh.path()), Some("x86_64")), "0123456789abcdef");
        // New content (other size and mtime): hashed again.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&bin, b"elf-two!").unwrap();
        let v2 = app_version_cached(Some(&cache), Some(tmp.path()), Some("x86_64"));
        assert_ne!(v2, v1);
        assert_eq!(v2, app_version_uncached(tmp.path(), "x86_64"));
    }

    #[test]
    fn deployed_current_root_activates_only_for_nix_store_exe() {
        let tmp = tempdir().unwrap();
        let state = tmp.path().join("state");
        let rev = state.join("newrev");
        fs::create_dir_all(rev.join("bin")).unwrap();
        fs::create_dir_all(rev.join("pi-ext")).unwrap();
        fs::write(rev.join("bin/perch"), b"elf").unwrap();
        fs::write(rev.join("pi-ext/perch.ts"), b"export {}").unwrap();
        std::os::unix::fs::symlink(&rev, state.join("current")).unwrap();

        // Dev/test binary outside /nix/store must ignore deployed `current`.
        assert_eq!(deployed_current_root_for(Path::new("/tmp/target/debug/perch"), &state), None);
        // Nix store binary follows live `current` instead of staying pinned to an old store path.
        assert_eq!(
            deployed_current_root_for(Path::new("/nix/store/oldhash-perch/bin/perch"), &state),
            Some(state.join("current"))
        );
    }

    #[test]
    fn check_node_upgrade_refuses_downgrade_and_allows_upgrades() {
        // Matching version hash: no push needed regardless of timestamps.
        assert_eq!(
            check_node_upgrade("aaaaaaaaaaaaaaaa", 100, Some("aaaaaaaaaaaaaaaa"), 200, false),
            UpgradeCheck::UpToDate
        );
        // Remote older than local: upgrade allowed.
        assert_eq!(
            check_node_upgrade("bbbbbbbbbbbbbbbb", 200, Some("aaaaaaaaaaaaaaaa"), 100, false),
            UpgradeCheck::Upgrade
        );
        // Legacy remote without buildTs (0): upgrade allowed.
        assert_eq!(
            check_node_upgrade("bbbbbbbbbbbbbbbb", 200, Some("aaaaaaaaaaaaaaaa"), 0, false),
            UpgradeCheck::Upgrade
        );
        // Fresh node without perch yet: bootstrap push allowed.
        assert_eq!(
            check_node_upgrade("bbbbbbbbbbbbbbbb", 200, None, 0, false),
            UpgradeCheck::Upgrade
        );
        // Same-timestamp dev rebuild with different content hash: allowed.
        assert_eq!(
            check_node_upgrade("bbbbbbbbbbbbbbbb", 200, Some("aaaaaaaaaaaaaaaa"), 200, false),
            UpgradeCheck::Upgrade
        );
        // Local older than remote: downgrade refused.
        assert_eq!(
            check_node_upgrade("aaaaaaaaaaaaaaaa", 100, Some("bbbbbbbbbbbbbbbb"), 200, false),
            UpgradeCheck::Downgrade { local_ts: 100, remote_ts: 200 }
        );
        // Unversioned local (0) against timestamped remote: downgrade refused.
        assert_eq!(
            check_node_upgrade("aaaaaaaaaaaaaaaa", 0, Some("bbbbbbbbbbbbbbbb"), 200, false),
            UpgradeCheck::Downgrade { local_ts: 0, remote_ts: 200 }
        );
        // Explicit override permits rollback when requested.
        assert_eq!(
            check_node_upgrade("aaaaaaaaaaaaaaaa", 100, Some("bbbbbbbbbbbbbbbb"), 200, true),
            UpgradeCheck::Upgrade
        );
    }

    #[test]
    fn app_build_ts_reads_the_tree_stamp() {
        let tmp = tempdir().unwrap();
        assert_eq!(app_build_ts(Some(tmp.path())), 0);
        fs::write(tmp.path().join("BUILD_TS"), "1796070000\n").unwrap();
        assert_eq!(app_build_ts(Some(tmp.path())), 1796070000);
    }
}

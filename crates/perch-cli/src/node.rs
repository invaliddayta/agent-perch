//! `perch node add|rm|list|key|ssh`: the devices the boss can start workers on (TS `nodeCmd`).

use crate::args::take_flag;
use perch_core::Paths;
use perch_core::node::{
    classify_ssh_error, get_node, host_alias, known_hosts, load_nodes, node_home, node_key,
    ready_node, remote_cmd, save_nodes, ssh_opts,
};
use perch_core::store::is_valid_name;
use perch_types::{Identity, Node};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};

/// `ssh-keygen -lf -` fingerprint (`SHA256:...`) of a public key line, or `?`.
fn fingerprint(key: &str) -> String {
    let child = Command::new("ssh-keygen")
        .args(["-lf", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return "?".into();
    };
    if let Some(mut i) = child.stdin.take() {
        let _ = writeln!(i, "{key}");
    }
    let out = child.wait_with_output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    out.unwrap_or_default().split(' ').nth(1).unwrap_or("?").to_string()
}

fn write_private(path: &std::path::Path, text: &str, append: bool) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).mode(0o600);
    if append {
        o.append(true);
    } else {
        o.truncate(true);
    }
    o.open(path)?.write_all(text.as_bytes())
}

/// Drop the pinned host key of `name` from the node known_hosts file.
fn unpin(paths: &Paths, name: &str) {
    let f = known_hosts(paths);
    let Ok(text) = std::fs::read_to_string(&f) else {
        return;
    };
    let prefix = format!("{} ", host_alias(name));
    let keep = text.split('\n').filter(|l| !l.is_empty() && !l.starts_with(&prefix));
    let body: String = keep.map(|l| format!("{l}\n")).collect();
    let _ = write_private(&f, &body, false);
}

pub fn node_cmd(paths: &Paths, args: Vec<String>) -> i32 {
    let sub = args.first().cloned();
    let mut a: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_deref() {
        Some("key") => crate::finish(node_key(paths).map(|k| format!("{k}\n{}", fingerprint(&k)))),
        Some("add") => add(paths, &mut a),
        Some("rm") => {
            let name = a.first().cloned().unwrap_or_default();
            let Some(n) = get_node(paths, &name) else {
                eprintln!("no node {name}");
                return 1;
            };
            let _ = Command::new("ssh")
                .args(ssh_opts(paths, &n))
                .args(["-O", "exit", &n.target])
                .stdin(Stdio::null())
                .output();
            let rest: Vec<Node> = load_nodes(paths).into_iter().filter(|x| x.name != name).collect();
            if let Err(e) = save_nodes(paths, &rest) {
                eprintln!("{e}");
                return 1;
            }
            unpin(paths, &n.name);
            println!("removed node {name} (its workers keep running there; their mirrors here show offline)");
            0
        }
        Some("ssh") => {
            // A command on a node (or a shell, without one), with the node key: plain ssh is refused there.
            let name = a.first().cloned().unwrap_or_default();
            let cmd: Vec<String> = a.iter().skip(1).cloned().collect();
            let Some(n) = get_node(paths, &name) else {
                let names: Vec<String> = load_nodes(paths).into_iter().map(|x| x.name).collect();
                let list = if names.is_empty() { "none".to_string() } else { names.join(", ") };
                eprintln!("no node {name}. Nodes: {list}");
                return 1;
            };
            // Forward PERCH_SESSION (for per-task approval scoping) and PERCH_IDENTITY.
            // When the caller runs under a sandboxed profile, wrap the remote command in
            // `<node_perch> identity-exec <id> -- ...` so the remote side keeps the same boundary.
            let session = std::env::var("PERCH_SESSION").ok().filter(|s| !s.is_empty());
            let identity = std::env::var("PERCH_IDENTITY")
                .ok()
                .and_then(|s| Identity::parse(&s));
            let env_session = session.map(|s| format!("PERCH_SESSION={s}"));
            let env_identity = identity.as_ref().map(|id| format!("PERCH_IDENTITY={id}"));
            let remote_perch = format!("{}/app/perch", node_home(&n));
            let joined = cmd.join(" ");
            let mut parts: Vec<&str> = Vec::new();
            if env_session.is_some() || env_identity.is_some() {
                parts.push("env");
                if let Some(e) = &env_session {
                    parts.push(e.as_str());
                }
                if let Some(e) = &env_identity {
                    parts.push(e.as_str());
                }
            }
            if let Some(id) = identity.as_ref()
                && id.is_sandboxed()
            {
                parts.extend([remote_perch.as_str(), "identity-exec", id.as_str(), "--"]);
            }
            if cmd.is_empty() {
                parts.extend(["bash", "-l"]);
            } else {
                parts.extend(["bash", "-c", joined.as_str()]);
            }
            let line = remote_cmd(&n, &parts);
            let mut c = Command::new("ssh");
            if cmd.is_empty() {
                c.arg("-tt");
            }
            c.args(ssh_opts(paths, &n)).args([&n.target, "--", &line]);
            let code = c.status().ok().and_then(|s| s.code());
            if code == Some(255) {
                let (state, _) = classify_ssh_error(Some(255), "");
                eprintln!("node {name}: {}? (perch node list shows its state)", state.as_str());
            }
            code.unwrap_or(1)
        }
        Some("list") | None => {
            let ns = load_nodes(paths);
            if ns.is_empty() {
                println!("no nodes. Add one: run node.sh on the device, then perch node add <name> <user@host>");
            }
            for n in ns {
                let state = match ready_node(paths, &n) {
                    Ok(h) => format!("on ({})", h.host),
                    Err(e) => strip_node_prefix(&e),
                };
                let target = format!("{}:{}", n.target, n.port);
                let note = n.note.as_deref().map(|x| format!("\n{:13}{x}", "")).unwrap_or_default();
                println!("{:<12} {target:<30} {state}{note}", n.name);
            }
            0
        }
        _ => {
            eprintln!(
                "usage: perch node add <name> <user@host> [...] | rm <name> | list | key | ssh <name> [command]"
            );
            1
        }
    }
}

/// TS: `.replace(/^node \S+ /, "")`.
fn strip_node_prefix(e: &str) -> String {
    if let Some(rest) = e.strip_prefix("node ")
        && let Some(i) = rest.find(char::is_whitespace)
        && i > 0
    {
        return rest[i + 1..].to_string();
    }
    e.to_string()
}

fn add(paths: &Paths, a: &mut Vec<String>) -> i32 {
    let port_raw = take_flag(a, "--port");
    let note = take_flag(a, "--note");
    let home = take_flag(a, "--home");
    let want = take_flag(a, "--fingerprint");
    let name = a.first().cloned().unwrap_or_default();
    let target = a.get(1).cloned().unwrap_or_default();
    // TS: Number(flag ?? 4322) must be an integer (ports outside 1..65535 fail at ssh-keyscan).
    let port = match port_raw.as_deref() {
        None => Some(4322u16),
        Some(p) => p.trim().parse::<u16>().ok(),
    };
    let usage = "usage: perch node add <name> <user@host> [--port 4322] [--note \"...\"] [--home DIR] [--fingerprint SHA256:...]";
    let (true, true, Some(port)) = (is_valid_name(&name), target.contains('@'), port) else {
        eprintln!("{usage}");
        return 1;
    };
    if let Err(e) = node_key(paths) {
        eprintln!("{e}");
        return 1;
    }
    let host = &target[target.find('@').map_or(0, |i| i + 1)..];
    let scan = Command::new("ssh-keyscan")
        .args(["-T", "5", "-p", &port.to_string(), "-t", "ed25519", host])
        .stdin(Stdio::null())
        .output();
    let perch_core::node::Ran { out, err, .. } = scan.into();
    let Some(line) = out.split('\n').find(|l| l.contains(" ssh-ed25519 ") && !l.starts_with('#')) else {
        let last = err.trim().split('\n').next_back().unwrap_or("");
        eprintln!("no ssh host key from {host}:{port}: is perch-node on there and the port open? {last}");
        return 1;
    };
    let key = line[line.find("ssh-ed25519 ").unwrap_or(0)..].trim().to_string();
    let got = fingerprint(&key);
    if let Some(w) = &want
        && *w != got
    {
        eprintln!("REFUSED: {host}:{port} has host key {got}, but node.sh printed {w}. Not pinned.");
        return 1;
    }
    unpin(paths, &name);
    if let Err(e) = write_private(&known_hosts(paths), &format!("{} {key}\n", host_alias(&name)), true) {
        eprintln!("{e}");
        return 1;
    }
    let n = Node { name: name.clone(), target: target.clone(), port, home, note };
    let mut all: Vec<Node> = load_nodes(paths).into_iter().filter(|x| x.name != name).collect();
    all.push(n.clone());
    if let Err(e) = save_nodes(paths, &all) {
        eprintln!("{e}");
        return 1;
    }
    let how = if want.is_some() { " (matches node.sh)" } else { " (compare it with what node.sh printed)" };
    println!("node {name}: {target} port {port}, host key {got} pinned{how}");
    match ready_node(paths, &n) {
        Ok(h) => println!("  on: {}, perch home {}, perch {}", h.host, h.home, h.version),
        Err(e) => println!("  {e}"),
    }
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn strip_prefix_like_ts() {
        assert_eq!(
            super::strip_node_prefix("node lap is off: connection refused"),
            "is off: connection refused"
        );
        assert_eq!(super::strip_node_prefix("something else"), "something else");
    }
}

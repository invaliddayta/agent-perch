//! Browser terminals (`web/term.ts`): a PTY running `tmux attach` through a grouped viewer
//! session (`__perch_view_*`) per connection, so each browser gets its own current window,
//! status bar and mouse setting without touching the real session.
//!
//! Sizing: a viewer never shrinks someone else's view unless asked to. While another client sizes
//! the window, this one attaches with ignore-size and shows the window at that size ("shared");
//! alone, it fits the window to the browser. Mode "fit" takes the size over; "passive" (hidden
//! tab) never sizes.
//!
//! Wire: binary frames are terminal output; text frames are JSON control messages.
//!   page -> here: {t:"in",d} {t:"size",cols,rows} {t:"mode",mode} {t:"ping"}
//!   here -> page: {t:"grid",cols,rows,shared,by} {t:"error",message} {t:"pong"}

use crate::app::App;
use crate::http::Query;
use crate::pty::Pty;
use crate::router::blocking;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use perch_core::node::{remote_cmd, split_target, ssh_opts};
use perch_core::store::node_live;
use perch_core::tmux::{tmux, tmux_socket};
use perch_types::{Node, NodeState};
use serde_json::json;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const VIEW_PREFIX: &str = "__perch_view_";
pub const IDLE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Fit,
    Passive,
}

#[derive(Debug, Clone)]
pub struct TermData {
    pub target: String,
    pub mode: Mode,
    pub cols: u16,
    pub rows: u16,
    pub node: Option<Node>,
    pub session: Option<String>,
}

/// Viewer sessions of open websockets. Any other viewer is a leftover.
#[derive(Default)]
pub struct Viewers(Mutex<HashSet<String>>);

fn clamp(v: Option<&serde_json::Value>, lo: i64, hi: i64, dflt: u16) -> u16 {
    let n = match v {
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().unwrap_or(if s.trim().is_empty() { 0.0 } else { f64::NAN }),
        _ => f64::NAN,
    };
    let f = n.floor();
    if f.is_finite() && f > 0.0 { (f as i64).clamp(lo, hi) as u16 } else { dflt }
}

fn clamp_q(q: Option<&str>, lo: i64, hi: i64, dflt: u16) -> u16 {
    clamp(q.map(|s| serde_json::Value::String(s.to_string())).as_ref(), lo, hi, dflt)
}

/// `termData()`: validate the target before the upgrade; an error text is a 400.
pub fn term_data(app: &App, q: &Query) -> Result<TermData, String> {
    let target = q.get("session").unwrap_or("").to_string();
    let cols = clamp_q(q.get("cols"), 20, 400, 80);
    let rows = clamp_q(q.get("rows"), 5, 200, 24);
    if let Some((node, session)) = split_target(&app.paths, &target) {
        let live = node_live(&app.paths, &node.name);
        match &live {
            Some(l) if l.state == NodeState::On => {}
            other => return Err(format!("node {} is {}", node.name, other.as_ref().map_or("not seen yet", |l| l.state.as_str()))),
        }
        if !live.and_then(|l| l.sessions).unwrap_or_default().contains(&session) {
            return Err(format!("no tmux session named {session} on {}", node.name));
        }
        return Ok(TermData { target, mode: Mode::Auto, cols, rows, node: Some(node), session: Some(session) });
    }
    if target.is_empty() || target.starts_with("__") || target.chars().any(|c| (c as u32) < 0x20 || c == ':') {
        return Err("bad session".into());
    }
    if !tmux(&["has-session", "-t", &format!("={target}")]).ok {
        return Err(format!("no tmux session named {target}"));
    }
    let mode = match q.get("mode") {
        Some("fit") => Mode::Fit,
        Some("passive") => Mode::Passive,
        _ => Mode::Auto,
    };
    Ok(TermData { target, mode, cols, rows, node: None, session: None })
}

/// Kill leftover viewer sessions: all of them at startup, later the ones no websocket owns
/// (older than 20 s).
pub fn reap_viewers(app: &App, all: bool) {
    let r = tmux(&["list-sessions", "-F", "#{session_name}\t#{session_created}"]);
    if !r.ok {
        return;
    }
    let now = perch_core::fs_util::now_ms() / 1000;
    let live = app.viewers.0.lock().unwrap().clone();
    for line in r.out.lines() {
        let mut it = line.split('\t');
        let (Some(name), created) = (it.next(), it.next().and_then(|c| c.parse::<u64>().ok()).unwrap_or(0)) else { continue };
        if !name.starts_with(VIEW_PREFIX) || live.contains(name) {
            continue;
        }
        if all || now.saturating_sub(created) > 20 {
            tmux(&["kill-session", "-t", &format!("={name}")]);
        }
    }
}

/// Other clients that currently size the target's windows (same session group, not ignore-size).
fn sizers(target: &str, client: Option<&str>) -> Vec<&'static str> {
    let group = tmux(&["display-message", "-p", "-t", &format!("={target}:"), "#{session_group}"]).out;
    let group = if group.is_empty() { target.to_string() } else { group };
    let r = tmux(&["list-clients", "-F", "#{client_name}\t#{client_session}\t#{session_group}\t#{client_flags}\t#{client_termname}"]);
    if !r.ok {
        return vec![];
    }
    let mut out = vec![];
    for line in r.out.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let (name, session, grp, flags) = (f.first().copied().unwrap_or(""), f.get(1).copied().unwrap_or(""), f.get(2).copied().unwrap_or(""), f.get(3).copied().unwrap_or(""));
        if Some(name) == client {
            continue;
        }
        let g = if grp.is_empty() { session } else { grp };
        if session != target && g != group {
            continue;
        }
        if flags.split(',').any(|x| x == "ignore-size") {
            continue;
        }
        out.push(if session.starts_with(VIEW_PREFIX) { "another browser" } else { "a terminal" });
    }
    out
}

fn window_size(viewer: &str) -> Option<(u16, u16)> {
    let r = tmux(&["display-message", "-p", "-t", &format!("={viewer}:"), "#{window_width} #{window_height}"]);
    let mut it = r.out.split(' ').map(|x| x.parse::<u16>().unwrap_or(0));
    match (it.next(), it.next()) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

struct Local {
    viewer: String,
    client: String,
    shared: bool,
    grid: Option<(u16, u16)>,
    by: Option<&'static str>,
}

/// Decide shared vs fit, set our client's flags and PTY size; the grid message to send, if any.
fn apply(d: &TermData, l: &mut Local, pty: &Pty, force: bool) -> Option<serde_json::Value> {
    let others = if d.mode == Mode::Fit { vec![] } else { sizers(&d.target, Some(&l.client)) };
    let shared = d.mode == Mode::Passive || !others.is_empty();
    if shared != l.shared || force {
        tmux(&["refresh-client", "-t", &l.client, "-f", if shared { "ignore-size" } else { "!ignore-size" }]);
        l.shared = shared;
    }
    let mut grid = (d.cols, d.rows);
    if shared {
        grid = window_size(&l.viewer).unwrap_or(grid);
    }
    let by = others.first().copied();
    if force || l.grid != Some(grid) || by != l.by {
        l.grid = Some(grid);
        l.by = by;
        pty.resize(grid.0, grid.1);
        return Some(json!({ "t": "grid", "cols": grid.0, "rows": grid.1, "shared": shared, "by": by }));
    }
    None
}

pub async fn send_json(ws: &mut WebSocket, v: serde_json::Value) -> bool {
    ws.send(Message::Text(v.to_string().into())).await.is_ok()
}

async fn close(ws: &mut WebSocket, code: u16, reason: &str) {
    let _ = ws.send(Message::Close(Some(CloseFrame { code, reason: reason.to_string().into() }))).await;
}

/// One terminal websocket, from open to close. A session on a node: `ssh -tt` there and attach
/// through a grouped viewer on the node's perch tmux server, which goes when we detach; the window
/// follows this browser's size.
pub async fn run(app: Arc<App>, mut ws: WebSocket, mut d: TermData) {
    let viewer = format!("{VIEW_PREFIX}{}", perch_core::fs_util::random_hex(4));
    let remote_grid = |d: &TermData| json!({ "t": "grid", "cols": d.cols, "rows": d.rows, "shared": false, "by": null });
    let cleanup = {
        let (app, viewer) = (app.clone(), viewer.clone());
        move || {
            app.viewers.0.lock().unwrap().remove(&viewer);
            std::thread::spawn(move || {
                tmux(&["kill-session", "-t", &format!("={viewer}")]);
            });
        }
    };
    let (pty, mut out, local) = if let Some(n) = &d.node {
        let target = format!("={}", d.session.as_deref().unwrap_or_default());
        let cmd = remote_cmd(
            n,
            &["sh", "-c", "exec tmux -L \"$PERCH_TMUX_SOCKET\" \"$@\"", "tmux", "new-session", "-t", &target, "-s", &viewer, ";", "set-option", "status", "off", ";", "set-option", "mouse", "on", ";", "set-option", "destroy-unattached", "on"],
        );
        let mut args = vec!["-tt".to_string()];
        args.extend(ssh_opts(&app.paths, n));
        args.extend([n.target.clone(), "--".into(), cmd]);
        let (pty, out) = match Pty::spawn("ssh", &args, &[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")], d.cols, d.rows) {
            Ok(x) => x,
            Err(e) => {
                send_json(&mut ws, json!({ "t": "error", "message": e.to_string() })).await;
                close(&mut ws, 1011, "attach failed").await;
                return;
            }
        };
        send_json(&mut ws, remote_grid(&d)).await;
        (Arc::new(pty), out, None)
    } else {
        app.viewers.0.lock().unwrap().insert(viewer.clone());
        let setup = {
            let (target, viewer, mode, cols, rows) = (d.target.clone(), viewer.clone(), d.mode, d.cols, d.rows);
            blocking(move || -> Result<(Pty, tokio::sync::mpsc::Receiver<Vec<u8>>, bool), String> {
                let made = tmux(&["new-session", "-d", "-s", &viewer, "-t", &format!("={target}")]);
                if !made.ok {
                    return Err(if made.err.is_empty() { "could not create a viewer session".into() } else { made.err });
                }
                // Viewer-only options: no status bar (rows are precious on a phone), wheel/touch scrolls.
                tmux(&["set-option", "-t", &format!("={viewer}:"), "status", "off"]);
                tmux(&["set-option", "-t", &format!("={viewer}:"), "mouse", "on"]);
                let start_shared = mode == Mode::Passive || (mode != Mode::Fit && !sizers(&target, None).is_empty());
                let mut args: Vec<String> = vec![];
                if let Some(s) = tmux_socket() {
                    args.extend(["-L".into(), s]);
                }
                args.push("attach-session".into());
                if start_shared {
                    args.extend(["-f".into(), "ignore-size".into()]);
                }
                args.extend(["-t".into(), format!("={viewer}")]);
                let (pty, rx) = Pty::spawn("tmux", &args, &[("TMUX", ""), ("TERM", "xterm-256color"), ("COLORTERM", "truecolor")], cols, rows)
                    .map_err(|e| format!("could not start tmux: {e}"))?;
                Ok((pty, rx, start_shared))
            })
        };
        let (pty, out, start_shared) = match setup.await {
            Ok(x) => x,
            Err(e) => {
                send_json(&mut ws, json!({ "t": "error", "message": e })).await;
                close(&mut ws, 1011, "attach failed").await;
                cleanup();
                return;
            }
        };
        // Find our client (its tty) so flags and sizes target only us.
        let mut client = None;
        for _ in 0..40 {
            let v = viewer.clone();
            let r = blocking(move || tmux(&["list-clients", "-t", &format!("={v}"), "-F", "#{client_name}"])).await;
            if r.ok && !r.out.is_empty() {
                client = r.out.lines().next().map(str::to_string);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let Some(client) = client else {
            send_json(&mut ws, json!({ "t": "error", "message": "tmux client did not attach" })).await;
            close(&mut ws, 1011, "attach failed").await;
            drop(pty);
            cleanup();
            return;
        };
        let v = viewer.clone();
        // Only now (an unattached session would go at once): the viewer goes with its last client.
        blocking(move || tmux(&["set-option", "-t", &format!("={v}:"), "destroy-unattached", "on"])).await;
        let local = Local { viewer: viewer.clone(), client, shared: start_shared, grid: None, by: None };
        (Arc::new(pty), out, Some(Arc::new(Mutex::new(local))))
    };
    let do_apply = |d: TermData, force: bool| {
        let (local, pty) = (local.clone().expect("a local terminal"), pty.clone());
        blocking(move || apply(&d, &mut local.lock().unwrap(), &pty, force))
    };
    if local.is_some()
        && let Some(g) = do_apply(d.clone(), true).await
    {
        send_json(&mut ws, g).await;
    }
    let mut tick = tokio::time::interval(Duration::from_millis(1500));
    tick.tick().await;
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.tick().await;
    let mut last_in = tokio::time::Instant::now();
    let mut stop = app.shutdown.subscribe();
    loop {
        tokio::select! {
            chunk = out.recv() => match chunk {
                Some(bytes) => if ws.send(Message::Binary(bytes.into())).await.is_err() { break },
                None => { close(&mut ws, 1000, "detached").await; break }
            },
            msg = ws.recv() => {
                last_in = tokio::time::Instant::now();
                let Some(Ok(msg)) = msg else { break };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) if local.is_some() => String::from_utf8_lossy(&b).into_owned(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(m) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                match m.get("t").and_then(|t| t.as_str()) {
                    Some("in") => if let Some(s) = m.get("d").and_then(|x| x.as_str()) && s.encode_utf16().count() <= 65536 {
                        pty.write(s.as_bytes());
                    },
                    Some("size") => {
                        d.cols = clamp(m.get("cols"), 20, 400, d.cols);
                        d.rows = clamp(m.get("rows"), 5, 200, d.rows);
                        let g = if local.is_some() {
                            do_apply(d.clone(), true).await
                        } else {
                            pty.resize(d.cols, d.rows);
                            Some(remote_grid(&d))
                        };
                        if let Some(g) = g && !send_json(&mut ws, g).await { break }
                    }
                    Some("mode") if local.is_some() => {
                        d.mode = match m.get("mode").and_then(|x| x.as_str()) { Some("fit") => Mode::Fit, Some("passive") => Mode::Passive, _ => Mode::Auto };
                        if let Some(g) = do_apply(d.clone(), true).await && !send_json(&mut ws, g).await { break }
                    }
                    Some("ping") if !send_json(&mut ws, json!({ "t": "pong" })).await => break,
                    _ => {}
                }
            }
            _ = tick.tick(), if local.is_some() => {
                // The session was closed: our grouped viewer would keep its windows alive. Let them go.
                let t = d.target.clone();
                if !blocking(move || tmux(&["has-session", "-t", &format!("={t}")]).ok).await {
                    send_json(&mut ws, json!({ "t": "error", "message": format!("The tmux session {} has ended.", d.target) })).await;
                    close(&mut ws, 1000, "session ended").await;
                    break;
                }
                if let Some(g) = do_apply(d.clone(), false).await && !send_json(&mut ws, g).await { break }
            }
            _ = ping.tick() => {
                if last_in.elapsed() > IDLE { close(&mut ws, 1001, "idle").await; break }
                if ws.send(Message::Ping(Vec::new().into())).await.is_err() { break }
            }
            _ = stop.changed() => { close(&mut ws, 1001, "server stopping").await; break }
        }
    }
    pty.kill();
    drop(pty);
    if local.is_some() {
        cleanup();
    }
}

/// Recent pane text (scrollback included) for reading and copying on a phone.
pub fn history(target: &str, lines: u32) -> Option<String> {
    if target.is_empty() || target.starts_with("__") {
        return None;
    }
    let r = tmux(&["capture-pane", "-p", "-J", "-S", &format!("-{lines}"), "-t", &format!("={target}:")]);
    r.ok.then(|| r.out.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_like_ts() {
        assert_eq!(clamp_q(Some("70"), 20, 400, 80), 70);
        assert_eq!(clamp_q(Some("5"), 20, 400, 80), 20);
        assert_eq!(clamp_q(Some("9999"), 20, 400, 80), 400);
        assert_eq!(clamp_q(Some("x"), 20, 400, 80), 80);
        assert_eq!(clamp_q(Some("-3"), 20, 400, 80), 80);
        assert_eq!(clamp_q(None, 5, 200, 24), 24);
        assert_eq!(clamp(Some(&json!(33.9)), 5, 200, 24), 33);
    }
}

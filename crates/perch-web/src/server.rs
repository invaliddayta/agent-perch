//! Listeners, HTTP/HTTPS sniffing, the periodic work of server.ts and graceful shutdown.

use crate::app::{spawn_pusher, App};
use crate::router::{handle, Conn};
use crate::tls::{self, Source};
use crate::{ServerConfig, WebOptions};
use axum::body::Body;
use axum::http::Request;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// A started server: its bound addresses and a handle to stop it.
pub struct Running {
    /// Bound plain listeners, in `WebOptions.listen` order, then the TLS listener (if any).
    pub addrs: Vec<SocketAddr>,
    app: Arc<App>,
    tasks: Vec<JoinHandle<()>>,
}

impl Running {
    /// Stop accepting, end streams and terminals, give open requests 5 s, stop the recognizer.
    pub async fn shutdown(self) {
        let _ = self.app.shutdown.send(true);
        for t in &self.tasks {
            t.abort();
        }
        self.app.resources.stop();
        self.app.stt.stop("exit").await;
        // Kill our viewer sessions (destroy-unattached would do it as well once the PTYs close).
        let a = self.app.clone();
        let _ = tokio::task::spawn_blocking(move || crate::term::reap_viewers(&a, true)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn serve_conn(app: Arc<App>, stream: TcpStream, tls_ok: bool) {
    let _ = stream.set_nodelay(true);
    // Peek the first byte: a TLS handshake (0x16) goes to rustls, anything else is plain HTTP.
    let mut first = [0u8; 1];
    let is_tls = tls_ok
        && matches!(tokio::time::timeout(Duration::from_secs(30), stream.peek(&mut first)).await, Ok(Ok(1)))
        && first[0] == 0x16;
    if is_tls {
        let Some(acc) = app.tls.acceptor() else { return };
        let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(30), acc.accept(stream)).await else { return };
        http1(app, TokioIo::new(s), true).await;
    } else {
        http1(app, TokioIo::new(stream), false).await;
    }
}

async fn http1<I>(app: Arc<App>, io: I, https: bool)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let mut stop = app.shutdown.subscribe();
    let a = app.clone();
    let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
        let a = a.clone();
        async move {
            req.extensions_mut().insert(Conn { https });
            let req = req.map(Body::new);
            Ok::<_, std::convert::Infallible>(handle(a, req).await)
        }
    });
    let conn = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30))
        .serve_connection(io, svc)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        _ = conn.as_mut() => {}
        _ = stop.changed() => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(Duration::from_secs(5), conn).await;
        }
    }
}

fn accept_loop(app: Arc<App>, l: TcpListener, tls_ok: bool) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut stop = app.shutdown.subscribe();
        loop {
            tokio::select! {
                r = l.accept() => match r {
                    Ok((s, _)) => { tokio::spawn(serve_conn(app.clone(), s, tls_ok)); }
                    Err(e) => {
                        eprintln!("perch web: accept: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                _ = stop.changed() => return,
            }
        }
    })
}

/// Port 0 and the 127.0.0.1 fallback listener must bind at once (tests, `PERCH_LOCAL_PORT`).
fn bind_now_or_fail(addr: SocketAddr) -> bool {
    addr.port() == 0 || addr.ip() == std::net::IpAddr::from([127, 0, 0, 1]) || addr.ip().is_unspecified()
}

fn url_of(addr: SocketAddr, tls: bool) -> String {
    format!("{}://{addr}", if tls { "https" } else { "http" })
}

/// As TS `bindLater`: bind, retrying every 5 s in the background while it fails (at boot the
/// Tailscale address comes up later). The other listeners serve meanwhile.
fn bind_later(app: Arc<App>, addr: SocketAddr, tls_ok: bool) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut stop = app.shutdown.subscribe();
        let mut said = false;
        loop {
            match TcpListener::bind(addr).await {
                Ok(l) => {
                    if said {
                        println!("listening on {} now", url_of(addr, tls_ok));
                    } else {
                        println!("listening {addr}");
                    }
                    if tls_ok && app.tls_port.lock().unwrap().is_none() {
                        *app.tls_port.lock().unwrap() = Some(addr.port());
                    }
                    // accept_loop runs until shutdown; awaiting it keeps this task the owner.
                    let _ = accept_loop(app.clone(), l, tls_ok).await;
                    return;
                }
                Err(e) => {
                    if !said {
                        eprintln!("cannot listen on {} yet ({e}); retrying every 5 s", url_of(addr, tls_ok));
                    }
                    said = true;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = stop.changed() => return,
            }
        }
    })
}

fn every(app: &Arc<App>, period: Duration, first: Duration, f: impl Fn(&Arc<App>) + Send + Sync + 'static) -> JoinHandle<()> {
    let app = app.clone();
    let f = Arc::new(f);
    tokio::spawn(async move {
        let mut stop = app.shutdown.subscribe();
        tokio::select! {
            _ = tokio::time::sleep(first) => {}
            _ = stop.changed() => return,
        }
        loop {
            let (a, f2) = (app.clone(), f.clone());
            let _ = tokio::task::spawn_blocking(move || f2(&a)).await;
            tokio::select! {
                _ = tokio::time::sleep(period) => {}
                _ = stop.changed() => return,
            }
        }
    })
}

/// Keep the heap small (perf, Rust-rewrite addition). A spend refresh over a big home clones its
/// whole index for a moment (perch-spend: ~150 MB transient on a 128 MiB seeded home; live heap
/// afterwards ~15 MB) and glibc keeps those pages spread over per-thread arenas: the idle RSS
/// ratchets up to 180-400 MB. One arena plus the trim every 5 s keeps it at ~25 MB between
/// refreshes. It only works when called before any thread exists, so the binary calls it first
/// thing in `main`, before building the Tokio runtime. Few concurrent users: one arena costs
/// nothing measurable.
pub fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only changes allocator tuning.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
}

fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free memory; it has no preconditions.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// `checkDead()`: agents whose pi vanished without a clean shutdown are marked dead once; the boss
/// and the user are told. Stillborn workers are removed. Agents on nodes: their node does it.
fn check_dead(app: &Arc<App>) {
    let p = &app.paths;
    let names = perch_core::store::list_agents(p);
    let deaths = perch_core::dead::mark_dead(p, |n| perch_core::store::agent_node(p, n).is_some(), &names);
    let removed = perch_core::tidy::tidy_stillborn(p, None);
    let local: Vec<String> = names.iter().filter(|n| perch_core::store::agent_node(p, n).is_none()).cloned().collect();
    for s in perch_core::scopes::stop_ended_scopes(p, &local, perch_core::fs_util::now_ms()) {
        eprintln!("perch web: stopped {} of ended worker {}", s.unit, s.agent);
    }
    for note in perch_core::review_feedback::sweep_review_feedback(
        p,
        perch_core::fs_util::now_ms(),
        perch_core::review_feedback::feedback_ttl_ms(),
    ) {
        eprintln!("perch web: {note}");
    }
    let act = |worker: &str, text: String| crate::router::chat(p, "act", text, Some(worker.into()));
    for d in &deaths {
        if removed.iter().any(|r| r.name == d.name) {
            continue;
        }
        if d.auto_ended {
            act(&d.name, format!("ended {}: its pi went away after its work was finished ({})", d.name, d.reason));
            continue;
        }
        act(&d.name, format!("{} died: {}", d.name, d.reason));
        if d.name != perch_types::BOSS {
            let m = perch_types::Msg::new(&d.name, perch_types::MsgKind::Error, d.notice.clone());
            let _ = perch_core::store::send_msg(p, perch_types::BOSS, m);
        }
    }
    for r in &removed {
        let what = if r.state == perch_types::State::Dead { "died at startup" } else { "ended before it started" };
        let by = r.replaced_by.as_ref().map(|b| format!(", replaced by {b}")).unwrap_or_default();
        act(&r.name, format!("removed {}: {what}{by}", r.name));
        crate::nodes::notice(p, r.notice.clone());
    }
    let dirs = perch_core::background::Dirs::from_env();
    let stalls = perch_core::stall::check_stalls(
        p,
        &dirs,
        |n| perch_core::store::agent_node(p, n).is_some(),
        &names,
        perch_core::fs_util::now_ms(),
    );
    perch_core::stall::emit_stall_alerts(p, &stalls);
    for s in &stalls {
        act(&s.name, format!("{} stalled: no session activity for {} min ({})", s.name, s.minutes, s.tool));
    }
    if !deaths.is_empty() || !removed.is_empty() || !stalls.is_empty() {
        app.push();
    }
}

/// `check_schedule()`: fires any due scheduled messages/spawns in `schedule.json` and pushes SSE updates.
fn check_schedule(app: &Arc<App>) {
    let p = &app.paths;
    if !p.schedule().exists() {
        return;
    }
    let events = perch_core::schedule::tick(p, perch_core::fs_util::now_ms());
    if events.is_empty() {
        return;
    }
    for ev in &events {
        if !ev.result.ok && !ev.result.skipped {
            eprintln!(
                "perch web: schedule {} -> {} failed: {}",
                ev.entry_id, ev.target, ev.result.detail
            );
            let worker = (ev.target != perch_types::BOSS).then(|| ev.target.clone());
            crate::router::chat(
                p,
                "act",
                format!("schedule {} failed: {}", ev.entry_id, ev.result.detail),
                worker,
            );
        }
    }
    app.push();
}

/// Sessions we typed /reload into: adopt when their pi shows up; give up after 45 s.
fn check_adopts(app: &Arc<App>) {
    if app.pending_adopts.lock().unwrap().is_empty() {
        return;
    }
    let present = perch_core::store::presences(&app.paths);
    let now = perch_core::fs_util::now_ms();
    let mut changed = false;
    let pending: Vec<_> = app.pending_adopts.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    for (session, a) in pending {
        let who = present.iter().find(|x| x.tmux.as_deref() == Some(session.as_str()));
        if let Some(who) = who.filter(|_| a.error.is_none()) {
            app.pending_adopts.lock().unwrap().remove(&session);
            crate::router::adopt(app, who, &a.name);
            changed = true;
        } else if a.error.is_none() && now.saturating_sub(a.since) > 45_000 {
            if let Some(x) = app.pending_adopts.lock().unwrap().get_mut(&session) {
                x.error = Some("pi did not show up after /reload. Is ~/.pi/agent/extensions/perch.ts installed?".into());
            }
            changed = true;
        } else if a.error.is_some() && now.saturating_sub(a.since) > 180_000 {
            app.pending_adopts.lock().unwrap().remove(&session);
            changed = true;
        }
    }
    if changed {
        app.push();
    }
}

/// Start the server on `opts.listen` (+ `opts.tls.listen`). Prints one `listening <addr>` line per
/// listener. `cfg.background: false` skips the periodic work that touches the machine.
pub async fn start(opts: WebOptions, cfg: ServerConfig) -> Result<Running, String> {
    crate::statics::preflight(&opts.dist)?;
    if opts.listen.is_empty() && opts.tls.is_none() {
        return Err("perch web: no listen address".into());
    }
    let background = cfg.background;
    let tls_src = match &opts.tls {
        Some(t) => Some(Source::Files { cert: t.cert.clone(), key: t.key.clone(), domain: cfg.tls_domain.clone() }),
        None if cfg.tls_fetch => Some(Source::Tailscale { domain: cfg.tls_domain.clone() }),
        None => None,
    };
    let fetch = cfg.tls_fetch;
    let app = App::new(&opts, cfg);
    let mut tasks = Vec::new();
    let mut addrs = Vec::new();
    // Given certificate files load before we listen, so the first request can be HTTPS. The
    // tailscale route (status + maybe `tailscale cert`, up to minutes) runs in the background.
    if let Some(src @ Source::Files { .. }) = &tls_src {
        let (a, s) = (app.clone(), src.clone());
        tokio::task::spawn_blocking(move || tls::refresh(&a.paths, &a.tls, &s, fetch)).await.map_err(|e| e.to_string())?;
    }
    let mut listeners = Vec::new();
    let mut later = Vec::new();
    let wanted = opts
        .listen
        .iter()
        .map(|a| (*a, tls_src.is_some()))
        .chain(opts.tls.as_ref().map(|t| (t.listen, true)));
    for (addr, tls_ok) in wanted {
        match TcpListener::bind(addr).await {
            Ok(l) => listeners.push((l, tls_ok)),
            Err(e) if bind_now_or_fail(addr) => return Err(format!("perch web: cannot listen on {addr}: {e}")),
            Err(_) => later.push((addr, tls_ok)),
        }
    }
    if listeners.is_empty() {
        return Err("perch web: no address could be bound yet and no 127.0.0.1 fallback (PERCH_LOCAL_PORT=off)".into());
    }
    for (addr, tls_ok) in later {
        tasks.push(bind_later(app.clone(), addr, tls_ok));
    }
    for (l, tls_ok) in listeners {
        let addr = l.local_addr().map_err(|e| e.to_string())?;
        println!("listening {addr}");
        addrs.push(addr);
        if tls_ok && app.tls_port.lock().unwrap().is_none() && !addr.ip().is_loopback() {
            *app.tls_port.lock().unwrap() = Some(addr.port());
        }
        tasks.push(accept_loop(app.clone(), l, tls_ok));
    }
    if tls_src.is_some() && app.tls_port.lock().unwrap().is_none() {
        *app.tls_port.lock().unwrap() = addrs.last().map(|a| a.port());
    }
    println!("perch web on http://{}/ (home {})", addrs[0], app.paths.root.display());

    spawn_pusher(app.clone());
    // `fingerprint()` every 700 ms: notify the phones and push on change; a push every 10 s anyway
    // (ages, liveness, tmux, GPU).
    {
        let a = app.clone();
        tasks.push(tokio::spawn(async move {
            let mut stop = a.shutdown.subscribe();
            let mut last: Vec<u64> = Vec::new();
            let mut tick = tokio::time::interval(Duration::from_millis(700));
            let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(10), Duration::from_secs(10));
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        let b = a.clone();
                        let f = tokio::task::spawn_blocking(move || crate::snapshot::fingerprint(&b)).await.unwrap_or_default();
                        if f != last {
                            last = f;
                            let b = a.clone();
                            let _ = tokio::task::spawn_blocking(move || b.notifier.check()).await;
                            a.push();
                        }
                    }
                    _ = beat.tick() => a.push(),
                    _ = stop.changed() => return,
                }
            }
        }));
    }
    tasks.push(every(&app, Duration::from_secs(5), Duration::from_secs(5), |a| a.approvals.check_approvals()));
    tasks.push(every(&app, Duration::from_secs(1), Duration::from_secs(1), check_adopts));
    if let Some(src) = tls_src {
        // Hourly is cheap when the certificate is fine; every minute until HTTPS is on.
        let a = app.clone();
        tasks.push(tokio::spawn(async move {
            let mut stop = a.shutdown.subscribe();
            let mut first = matches!(src, Source::Tailscale { .. });
            loop {
                let wait = if first { 0 } else if a.tls.acceptor().is_some() && matches!(src, Source::Tailscale { .. }) { 3600 } else { 60 };
                first = false;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                    _ = stop.changed() => return,
                }
                let (b, s) = (a.clone(), src.clone());
                let _ = tokio::task::spawn_blocking(move || tls::refresh(&b.paths, &b.tls, &s, fetch)).await;
            }
        }));
    }
    if background {
        {
            let a = app.clone();
            let _ = tokio::task::spawn_blocking(move || crate::term::reap_viewers(&a, true)).await;
        }
        tasks.push(every(&app, Duration::from_secs(5), Duration::ZERO, |a| {
            trim_heap();
            let hw = a.devices.poll_local();
            a.archive.archive(&hw.host.clone(), perch_types::NodeState::On, Some(hw), perch_core::fs_util::now_ms());
        }));
        {
            let a = app.clone();
            tasks.push(tokio::spawn(async move {
                let mut stop = a.shutdown.subscribe();
                let mut swept: Option<std::time::Instant> = None;
                loop {
                    a.resources.start(&a.paths);
                    // The upload archive pass rides this 60 s timer, once an hour.
                    if swept.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
                        swept = Some(std::time::Instant::now());
                        let b = a.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let open: Vec<String> = b.approvals.list_approvals(false).iter().filter_map(|x| serde_json::to_string(x).ok()).collect();
                            for s in perch_core::uploads::archive_now(&b.paths, &open) {
                                eprintln!("perch web: {s}");
                            }
                            let _ = perch_core::review_feedback::sweep_orphaned_delivery_files(
                                &b.paths,
                                perch_core::fs_util::now_ms(),
                                perch_core::review_feedback::feedback_ttl_ms(),
                            );
                        })
                        .await;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                        _ = stop.changed() => return,
                    }
                }
            }));
        }
        tasks.push(every(&app, Duration::from_secs(5), Duration::from_secs(5), check_dead));
        tasks.push(every(&app, Duration::from_secs(2), Duration::from_secs(1), check_schedule));
        tasks.push(every(&app, Duration::from_secs(20), Duration::from_secs(20), |a| crate::term::reap_viewers(a, false)));
        // The spend index: at once, then every 30 s (scans run on the Tokio index task).
        {
            let a = app.clone();
            tasks.push(tokio::spawn(async move {
                let mut stop = a.shutdown.subscribe();
                loop {
                    let b = a.clone();
                    if let Ok(owners) = tokio::task::spawn_blocking(move || {
                        let agents = crate::snapshot::managed_agents(&b);
                        crate::snapshot::spend_owners(&b, &agents, true)
                    })
                    .await
                    {
                        a.spend.refresh(owners);
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                        _ = stop.changed() => return,
                    }
                }
            }));
        }
        crate::nodes::start(app.clone());
    }
    Ok(Running { addrs, app, tasks })
}

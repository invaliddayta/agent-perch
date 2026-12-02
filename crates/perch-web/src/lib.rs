//! Perch web server: the Rust port of `web/server.ts` and its helpers
//! (`devices`, `files`, `nodes`, `notify`, `resources`, `stt`, `telemetry`, `term`, `tls`)
//! glued to the already-ported crates (`perch-core`, `perch-spend`, `perch-usage`,
//! `perch-approvals`, `perch-stt`, `perch-hw`).
//!
//! Contract used by `perch-cli`: `perch web` builds a [`WebOptions`] from flags/env and awaits
//! [`serve`]. Everything else the TS server read from the environment (`PERCH_PUBLIC_URL`,
//! `PERCH_TLS_DOMAIN`, `PERCH_STT_*`, `PERCH_PUSH_HB_MS`, `PERCH_UPLOAD_MAX`, ...) is read by
//! [`ServerConfig::from_env`]; tests build a [`ServerConfig`] directly and use [`start`].

mod app;
mod background;
mod devices;
mod files;
pub mod http;
mod nodes;
mod notify;
mod pty;
mod resources;
mod review_media;
mod router;
mod server;
mod snapshot;
mod statics;
mod stream;
mod stt;
mod telemetry;
mod term;
mod tls;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use server::{start, tune_allocator, Running};
pub use tls::cert_not_after;

/// Everything the server needs; the CLI fills it from flags and env
/// (`PERCH_HOME`, `PERCH_WEB_DIST`, `PERCH_HOSTNAMES`, `PERCH_TLS_*`, ...).
#[derive(Debug, Clone)]
pub struct WebOptions {
    /// `$PERCH_HOME` (defaults to `~/.perch`).
    pub home: PathBuf,
    /// Prebuilt immutable UI bundle (`PERCH_WEB_DIST`); never rebuilt or wiped by the server.
    pub dist: PathBuf,
    /// Listen addresses; port 0 is allowed (tests) and the bound address is reported on stdout
    /// as one line `listening <addr>` per listener.
    pub listen: Vec<SocketAddr>,
    /// Optional TLS listener (Tailscale cert/key PEM paths) and its address.
    pub tls: Option<TlsOptions>,
    /// Accepted Host names (`PERCH_HOSTNAMES`), in addition to loopback/IP literals.
    pub hostnames: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TlsOptions {
    pub listen: SocketAddr,
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// Settings the TS server took from the environment. [`ServerConfig::from_env`] reads them the
/// way `web/*.ts` did; tests construct one directly so parallel servers never share env.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// `PERCH_PUBLIC_URL`, with a trailing `/` (the `tailscale serve` HTTPS address).
    pub public_url: Option<String>,
    /// `PERCH_TLS_DOMAIN`: the certificate's name (else `tailscale status`, else the one cert in `tls/`).
    pub tls_domain: Option<String>,
    /// Ask `tailscale cert` for a new certificate when ours is missing or expires within 30 days.
    pub tls_fetch: bool,
    /// `PERCH_NODE_FROM || PERCH_HOST`: the boss address written into `/node.sh`.
    pub node_from: String,
    /// `PERCH_VERSION` (the TS server showed `git log -1 --format="%h %cs"`).
    pub version: Option<String>,
    /// `PERCH_STT_CMD` (space-split) or `<current exe> stt-worker`.
    pub stt_cmd: Vec<String>,
    /// `PERCH_STT_MODEL` (default `$PERCH_HOME/models/fluid-speech-pro-fp16`).
    pub stt_model: PathBuf,
    /// `PERCH_STT_IDLE_MIN` (default 30 min): the recognizer exits after this long unused.
    pub stt_idle: Duration,
    /// `PERCH_PUSH_HB_MS` (default 2 min): comment line on `/api/push`.
    pub push_heartbeat: Duration,
    /// `PERCH_UPLOAD_MAX` (default 200 MiB).
    pub upload_max: u64,
    /// `PERCH_SUBAGENT_RUNS` (default `/tmp/pi-subagents-uid-<uid>/async-subagent-runs`).
    pub subagent_runs: PathBuf,
    /// `PERCH_JOB_STATE` (default `${XDG_STATE_HOME:-~/.local/state}/agent-job`).
    pub job_state: PathBuf,
    /// `PERCH_JOB_UNITS` (default `/run/user/<uid>/systemd/units`): `invocation:<unit>` exists
    /// while a `job run` unit is active. `None`: trust the job's `meta` state.
    pub job_units: Option<PathBuf>,
    /// Telemetry archive root (`~/data/perch/telemetry` for `~/.perch`, else `$PERCH_HOME/telemetry`).
    pub telemetry_dir: PathBuf,
    /// Periodic work that touches the machine (hardware sampling, resources, node sync, dead
    /// agents, spend scans, viewer reaping). Off in most tests.
    pub background: bool,
    /// Usage readings without credentials or network (tests): pi dir and auth file inside the
    /// home (absent), provider URLs on a closed loopback port.
    pub usage_offline: bool,
}

impl ServerConfig {
    pub fn from_env(home: &Path) -> Self {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let bg = perch_core::background::Dirs::from_env();
        let stt_cmd = match env("PERCH_STT_CMD") {
            Some(c) => c.split(' ').map(str::to_string).collect(),
            None => vec![
                std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "perch".into()),
                "stt-worker".into(),
            ],
        };
        Self {
            public_url: env("PERCH_PUBLIC_URL").map(|u| if u.ends_with('/') { u } else { format!("{u}/") }),
            tls_domain: env("PERCH_TLS_DOMAIN"),
            tls_fetch: env("PERCH_TLS").as_deref() != Some("off"),
            node_from: env("PERCH_NODE_FROM").or_else(|| env("PERCH_HOST")).unwrap_or_else(|| "127.0.0.1".into()),
            version: env("PERCH_VERSION"),
            stt_cmd,
            stt_model: env("PERCH_STT_MODEL").map(PathBuf::from).unwrap_or_else(|| home.join("models/fluid-speech-pro-fp16")),
            stt_idle: Duration::from_secs_f64(env("PERCH_STT_IDLE_MIN").and_then(|v| v.parse::<f64>().ok()).unwrap_or(30.0).max(0.0) * 60.0),
            push_heartbeat: Duration::from_millis(env("PERCH_PUSH_HB_MS").and_then(|v| v.parse().ok()).filter(|&v: &u64| v > 0).unwrap_or(120_000)),
            upload_max: perch_core::store::upload_max(),
            subagent_runs: bg.subagent_runs,
            job_state: bg.job_state,
            job_units: bg.job_units,
            telemetry_dir: telemetry_dir_for(home),
            background: true,
            usage_offline: false,
        }
    }
}

/// `~/data/perch/telemetry` for the default home, else `<home>/telemetry` (as perch-core's
/// `telemetry_dir()`, but for an explicit home instead of `$PERCH_HOME`).
pub fn telemetry_dir_for(home: &Path) -> PathBuf {
    let user = perch_core::paths::user_home();
    let h = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let def = user.join(".perch");
    let def = std::fs::canonicalize(&def).unwrap_or(def);
    if h == def { user.join("data/perch/telemetry") } else { home.join("telemetry") }
}

/// `state.version` when `PERCH_VERSION` is unset: the crate version plus a hash of the served
/// `index.html`, which names the content-hashed wasm/js/css. A new UI build changes it, so open
/// pages offer a reload after a deploy (TS: `git log -1` of the app checkout).
pub fn dist_version(dist: &Path) -> String {
    let page = std::fs::read(dist.join("index.html")).unwrap_or_default();
    // FNV-1a 64: stable across Rust versions (DefaultHasher is not guaranteed to be).
    let h = page.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    format!("{:08x} {}", h >> 32, env!("CARGO_PKG_VERSION"))
}

/// Runs the server until SIGTERM/SIGINT.
pub async fn serve(opts: WebOptions) -> Result<(), String> {
    let mut cfg = ServerConfig::from_env(&opts.home);
    if cfg.version.is_none() {
        cfg.version = Some(dist_version(&opts.dist));
    }
    let running = start(opts, cfg).await?;
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    println!("perch web: shutting down");
    running.shutdown().await;
    Ok(())
}

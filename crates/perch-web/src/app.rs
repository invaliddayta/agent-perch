//! Shared server state and the change push (`push()` of server.ts), coalesced: any number of
//! push requests while a snapshot is being built produce one more snapshot, not one each.

use crate::devices::Devices;
use crate::notify::Notifier;
use crate::resources::Resources;
use crate::stt::Recognizer;
use crate::telemetry::Archive;
use crate::term::Viewers;
use crate::tls::TlsState;
use crate::{ServerConfig, WebOptions};
use perch_approvals::ApprovalStore;
use perch_core::paths::Paths;
use perch_spend::SpendService;
use perch_stt::DictationStore;
use perch_usage::UsageService;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, watch, Notify};

/// A tmux session we typed `/reload` into, waiting for its pi to announce itself.
#[derive(Debug, Clone)]
pub struct PendingAdopt {
    pub name: String,
    pub since: u64,
    pub error: Option<String>,
}

pub struct Pusher {
    wake: Notify,
    /// The live snapshot (`stream::live`); each `/api/events` connection diffs it against the last one it sent.
    pub tx: broadcast::Sender<Arc<serde_json::Value>>,
}

impl Pusher {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(16);
        Self { wake: Notify::new(), tx }
    }
    /// Ask for a fresh snapshot on every `/api/events` stream (no-op without listeners).
    pub fn push(&self) {
        if self.tx.receiver_count() > 0 {
            self.wake.notify_one();
        }
    }
}

pub struct App {
    pub paths: Paths,
    pub dist: PathBuf,
    pub cfg: ServerConfig,
    pub names: HashSet<String>,
    pub tailnet: Mutex<(u64, Option<String>)>,
    pub pusher: Arc<Pusher>,
    pub notifier: Arc<Notifier>,
    pub approvals: ApprovalStore,
    pub usage: UsageService,
    pub spend: SpendService,
    pub dictation: DictationStore,
    pub devices: Devices,
    pub archive: Archive,
    pub resources: Resources,
    pub stt: Arc<Recognizer>,
    pub viewers: Viewers,
    pub tls: Arc<TlsState>,
    pub pending_adopts: Mutex<HashMap<String, PendingAdopt>>,
    /// The last `Status.background` scan: (when, agent-name key, result).
    pub background_cache: Mutex<Option<crate::background::Scan>>,
    pub model_cache: Mutex<crate::snapshot::ModelCache>,
    pub brief_where: Mutex<HashMap<String, (u64, Option<String>)>>,
    pub shutdown: watch::Sender<bool>,
    /// The port the TLS front listens on (for `secureUrl`).
    pub tls_port: Mutex<Option<u16>>,
}

impl App {
    pub fn new(opts: &WebOptions, cfg: ServerConfig) -> Arc<App> {
        let paths = Paths::new(opts.home.clone());
        let pusher = Arc::new(Pusher::new());
        let notifier = Arc::new(Notifier::new(paths.clone()));
        let n2 = notifier.clone();
        let approvals = ApprovalStore::with_notify(
            paths.clone(),
            Arc::new(move |spec: perch_approvals::NotifySpec| {
                n2.emit(spec.kind, spec.tag, spec.title, spec.body, spec.link, spec.worker);
            }),
        );
        let usage = if cfg.usage_offline {
            let none = paths.root.join(".no-pi");
            UsageService::new(perch_usage::UsageConfig {
                auth_path: none.join("auth.json"),
                claude_url: "http://127.0.0.1:9/".into(),
                chatgpt_url: "http://127.0.0.1:9/".into(),
                mistral_url: "http://127.0.0.1:9/".into(),
                timeout: std::time::Duration::from_secs(1),
                clock: Arc::new(perch_core::fs_util::now_ms),
            })
        } else {
            UsageService::new(perch_usage::UsageConfig::from_env())
        };
        let p2 = pusher.clone();
        usage.on_usage_change(move || p2.push());
        let p3 = pusher.clone();
        let spend = SpendService::with_tokio_index(paths.clone(), paths.spend_index(), move || p3.push());
        let mut names: HashSet<String> = HashSet::new();
        let host = perch_core::dead::hostname();
        let public_host = cfg.public_url.as_deref().and_then(crate::http::origin_host).map(|h| {
            // hostname only, no port
            if h.starts_with('[') { h.split(']').next().map(|s| format!("{s}]")).unwrap_or(h) } else { h.split(':').next().unwrap_or("").to_string() }
        });
        for n in ["localhost".to_string(), host]
            .into_iter()
            .chain(public_host)
            .chain(cfg.tls_domain.clone())
            .chain(opts.hostnames.iter().flat_map(|h| h.split(',').map(str::to_string).collect::<Vec<_>>()))
        {
            let n = n.trim().to_ascii_lowercase();
            let n = n.trim_end_matches('.');
            if !n.is_empty() {
                names.insert(n.to_string());
            }
        }
        let (shutdown, _) = watch::channel(false);
        Arc::new(App {
            dictation: DictationStore::new(paths.clone()),
            devices: Devices::new(),
            archive: Archive::new(paths.clone(), cfg.telemetry_dir.clone()),
            resources: Resources::new(),
            stt: Arc::new(Recognizer::new(&cfg, &paths.root)),
            viewers: Viewers::default(),
            tls: Arc::new(TlsState::default()),
            paths,
            dist: opts.dist.clone(),
            names,
            tailnet: Mutex::new((0, None)),
            pusher,
            notifier,
            approvals,
            usage,
            spend,
            pending_adopts: Mutex::new(HashMap::new()),
            background_cache: Mutex::new(None),
            model_cache: Mutex::default(),
            brief_where: Mutex::new(HashMap::new()),
            shutdown,
            tls_port: Mutex::new(None),
            cfg,
        })
    }

    pub fn push(&self) {
        self.pusher.push();
    }

    /// `secureUrl`: PERCH_PUBLIC_URL, else our own HTTPS address once there is a certificate.
    pub fn secure_url(&self) -> Option<String> {
        if let Some(u) = &self.cfg.public_url {
            return Some(u.clone());
        }
        let port = (*self.tls_port.lock().unwrap())?;
        let domain = self.tls.domain()?;
        Some(format!("https://{domain}:{port}"))
    }

    /// `knownHost()`: no Host, IP literals, our names, the tailnet name (looked up at most once
    /// a minute while unknown).
    pub fn known_host(&self, host: Option<&str>) -> bool {
        let Some(host) = host else { return true };
        let (ok, name) = crate::http::host_is_literal_or_named(host, &self.names);
        if ok {
            return true;
        }
        let mut t = self.tailnet.lock().unwrap();
        let now = perch_core::fs_util::now_ms();
        if t.1.is_none() && now.saturating_sub(t.0) > 60_000 {
            let found = crate::tls::tailnet_name(&self.paths, self.cfg.tls_domain.as_deref()).map(|s| s.to_ascii_lowercase());
            *t = (now, found);
        }
        t.1.as_deref() == Some(name.as_str())
    }
}

/// The one task that builds snapshots for `/api/events` (coalescing requests).
pub fn spawn_pusher(app: Arc<App>) {
    tokio::spawn(async move {
        let mut stop = app.shutdown.subscribe();
        loop {
            tokio::select! {
                _ = app.pusher.wake.notified() => {}
                _ = stop.changed() => return,
            }
            if app.pusher.tx.receiver_count() == 0 {
                continue;
            }
            let a = app.clone();
            let Ok(v) = tokio::task::spawn_blocking(move || crate::stream::live(&crate::snapshot::state(&a))).await else { continue };
            let _ = app.pusher.tx.send(Arc::new(v));
        }
    });
}

//! Provider quota fetchers (Claude, ChatGPT, Mistral Vibe), read-only auth.json reading,
//! caching/cooldown, HTTP 429 Retry-After, redirect refusal, and credential isolation.

use crate::parse::{parse_chatgpt_at, parse_claude, parse_mistral, ParsedUsage};
use chrono::DateTime;
use perch_core::fs_util::now_ms;
use perch_core::paths::pi_dir;
use perch_types::Subscription;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use reqwest::redirect::Policy;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

pub const FRESH_MS: u64 = 5 * 60_000;
pub const FORCE_MIN_MS: u64 = 30_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// `Date.UTC(2100, 0, 1)` in milliseconds.
pub const MISTRAL_VIBE_EXPIRES_MS: u64 = 4_102_444_800_000;

const DEFAULT_CLAUDE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const DEFAULT_CHATGPT_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const DEFAULT_MISTRAL_URL: &str = "https://api.mistral.ai/v1/billing/budget";

pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Clone)]
pub struct UsageConfig {
    pub auth_path: PathBuf,
    pub claude_url: String,
    pub chatgpt_url: String,
    pub mistral_url: String,
    pub timeout: Duration,
    pub clock: ClockFn,
}

impl UsageConfig {
    pub fn from_env() -> Self {
        let auth_path = env_nonempty("PERCH_USAGE_AUTH")
            .map(PathBuf::from)
            .unwrap_or_else(|| pi_dir().join("auth.json"));
        Self {
            auth_path,
            claude_url: env_nonempty("PERCH_USAGE_CLAUDE_URL")
                .unwrap_or_else(|| DEFAULT_CLAUDE_URL.to_string()),
            chatgpt_url: env_nonempty("PERCH_USAGE_CHATGPT_URL")
                .unwrap_or_else(|| DEFAULT_CHATGPT_URL.to_string()),
            mistral_url: env_nonempty("PERCH_USAGE_MISTRAL_URL")
                .unwrap_or_else(|| DEFAULT_MISTRAL_URL.to_string()),
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            clock: Arc::new(now_ms),
        }
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

#[derive(Debug, Clone)]
struct Cred {
    access: String,
    expires: Option<u64>,
    account_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderKind {
    Claude,
    Chatgpt,
    Mistral,
}

struct ProviderSpec {
    kind: ProviderKind,
    id: &'static str,
    name: &'static str,
    auth: &'static str,
    no_credential: Option<&'static str>,
    fresh_ms: u64,
    force_min_ms: u64,
}

const PROVIDERS: [ProviderSpec; 3] = [
    ProviderSpec {
        kind: ProviderKind::Claude,
        id: "claude",
        name: "Claude",
        auth: "anthropic",
        no_credential: None,
        fresh_ms: FRESH_MS,
        force_min_ms: FORCE_MIN_MS,
    },
    ProviderSpec {
        kind: ProviderKind::Chatgpt,
        id: "chatgpt",
        name: "ChatGPT",
        auth: "openai-codex",
        no_credential: None,
        fresh_ms: FRESH_MS,
        force_min_ms: FORCE_MIN_MS,
    },
    ProviderSpec {
        kind: ProviderKind::Mistral,
        id: "mistral",
        name: "Mistral Vibe",
        auth: "mistral",
        no_credential: Some("No Pi Vibe login"),
        fresh_ms: FRESH_MS,
        force_min_ms: FORCE_MIN_MS,
    },
];

struct Entry {
    sub: Subscription,
    good: Option<(ParsedUsage, u64)>,
    tried: Option<u64>,
    retry_at: Option<u64>,
    in_flight: Option<watch::Receiver<bool>>,
}

impl Entry {
    fn loading(spec: &ProviderSpec) -> Self {
        Self {
            sub: Subscription {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                plan: None,
                status: "loading".to_string(),
                error: None,
                at: None,
                five_hour: None,
                week: None,
                allowance: None,
                limit_reached: None,
                details: Vec::new(),
            },
            good: None,
            tried: None,
            retry_at: None,
            in_flight: None,
        }
    }
}

/// Subscription quota service with read-only `auth.json` access, per-provider caching/cooldown,
/// and coalesced background refreshes.
#[derive(Clone)]
pub struct UsageService {
    config: UsageConfig,
    client: reqwest::Client,
    entries: Arc<Vec<Mutex<Entry>>>,
    on_change: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl UsageService {
    pub fn new(config: UsageConfig) -> Self {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(config.timeout)
            .build()
            .expect("failed to build reqwest client");
        let entries = PROVIDERS
            .iter()
            .map(|spec| Mutex::new(Entry::loading(spec)))
            .collect();
        Self {
            config,
            client,
            entries: Arc::new(entries),
            on_change: Arc::new(Mutex::new(None)),
        }
    }

    /// Register a callback invoked whenever any provider reading completes.
    pub fn on_usage_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.on_change.lock().unwrap() = Some(Arc::new(f));
    }

    /// Returns cached readings immediately; starts background reads for stale/uninitialized entries.
    pub fn usage(&self) -> Vec<Subscription> {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            for idx in 0..PROVIDERS.len() {
                let svc = self.clone();
                rt.spawn(async move {
                    svc.refresh_one(idx, false).await;
                });
            }
        }
        self.snapshot()
    }

    /// Awaits non-forced refreshes (respecting the 5m cache TTL) and returns readings.
    pub async fn usage_ready(&self) -> Vec<Subscription> {
        tokio::join!(
            self.refresh_one(0, false),
            self.refresh_one(1, false),
            self.refresh_one(2, false),
        );
        self.snapshot()
    }

    /// Forces a refresh (subject to the 30s cooldown and 429 Retry-After) and returns readings.
    pub async fn refresh_usage(&self) -> Vec<Subscription> {
        tokio::join!(
            self.refresh_one(0, true),
            self.refresh_one(1, true),
            self.refresh_one(2, true),
        );
        self.snapshot()
    }

    /// Returns the currently cached subscriptions without triggering any network requests.
    pub fn snapshot(&self) -> Vec<Subscription> {
        self.entries
            .iter()
            .map(|m| m.lock().unwrap().sub.clone())
            .collect()
    }

    async fn refresh_one(&self, idx: usize, force: bool) {
        let spec = &PROVIDERS[idx];
        enum Action {
            Wait(watch::Receiver<bool>),
            Skip,
            Run(watch::Sender<bool>),
        }
        let action = {
            let mut entry = self.entries[idx].lock().unwrap();
            if let Some(rx) = entry.in_flight.clone() {
                Action::Wait(rx)
            } else {
                let now = (self.config.clock)();
                let blocked_retry = entry.retry_at.is_some_and(|ra| now < ra);
                let blocked_age = entry.tried.is_some_and(|tried| {
                    let min_age = if force {
                        spec.force_min_ms
                    } else {
                        spec.fresh_ms
                    };
                    now.saturating_sub(tried) < min_age
                });
                if blocked_retry || blocked_age {
                    Action::Skip
                } else {
                    let (tx, rx) = watch::channel(false);
                    entry.in_flight = Some(rx);
                    Action::Run(tx)
                }
            }
        };

        let tx = match action {
            Action::Skip => return,
            Action::Wait(mut rx) => {
                let _ = rx.wait_for(|&done| done).await;
                return;
            }
            Action::Run(tx) => tx,
        };

        self.read_provider(idx).await;

        {
            let mut entry = self.entries[idx].lock().unwrap();
            entry.in_flight = None;
        }
        let _ = tx.send(true);

        let cb = self.on_change.lock().unwrap().clone();
        if let Some(f) = cb {
            f();
        }
    }

    fn read_cred(&self, provider: &str) -> Option<Cred> {
        let text = fs::read_to_string(&self.config.auth_path).ok()?;
        let root: Value = serde_json::from_str(&text).ok()?;
        let c = root.as_object()?.get(provider)?.as_object()?;
        if provider == "mistral" {
            let is_oauth = c.get("type").and_then(Value::as_str) == Some("oauth");
            let empty_refresh = c.get("refresh").and_then(Value::as_str) == Some("");
            let exact_expires = c
                .get("expires")
                .and_then(Value::as_f64)
                .is_some_and(|e| e == (MISTRAL_VIBE_EXPIRES_MS as f64));
            if !(is_oauth && empty_refresh && exact_expires) {
                return None;
            }
        }
        let access = c
            .get("access")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let expires = c
            .get("expires")
            .and_then(Value::as_f64)
            .filter(|e| e.is_finite() && *e > 0.0)
            .map(|e| e as u64);
        let account_id = c
            .get("accountId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(Cred {
            access,
            expires,
            account_id,
        })
    }

    async fn read_provider(&self, idx: usize) {
        let spec = &PROVIDERS[idx];
        let now_start = (self.config.clock)();

        let last: Option<(ParsedUsage, u64)> = {
            let mut entry = self.entries[idx].lock().unwrap();
            entry.tried = Some(now_start);
            entry.good.clone()
        };

        let fallback_sub = |status: &str, err: String| -> Subscription {
            match &last {
                Some((good, at)) => good.to_subscription(status, Some(*at), Some(err)),
                None => ParsedUsage::empty(spec.id, spec.name).to_subscription(status, None, Some(err)),
            }
        };

        let Some(cred) = self.read_cred(spec.auth) else {
            let mut entry = self.entries[idx].lock().unwrap();
            if let Some(msg) = spec.no_credential {
                entry.good = None;
                entry.sub = ParsedUsage::empty(spec.id, spec.name).to_subscription(
                    "unavailable",
                    None,
                    Some(msg.to_string()),
                );
            } else {
                entry.sub = fallback_sub("none", "not logged in with pi".to_string());
            }
            return;
        };

        if let Some(exp) = cred.expires
            && exp <= (self.config.clock)() {
                let mut entry = self.entries[idx].lock().unwrap();
                entry.sub = fallback_sub(
                    "expired",
                    "token expired, renews on the next pi use".to_string(),
                );
                return;
            }

        let outcome = self.fetch_and_parse(spec, &cred).await;
        let mut entry = self.entries[idx].lock().unwrap();
        match outcome {
            Ok((parsed, at)) => {
                entry.good = Some((parsed.clone(), at));
                entry.sub = parsed.to_subscription("ok", Some(at), None);
            }
            Err(FetchError { msg, retry_at }) => {
                if let Some(ra) = retry_at {
                    entry.retry_at = Some(ra);
                }
                let truncated: String = msg.chars().take(120).collect();
                entry.sub = fallback_sub("unavailable", truncated);
            }
        }
    }

    async fn fetch_and_parse(
        &self,
        spec: &ProviderSpec,
        cred: &Cred,
    ) -> Result<(ParsedUsage, u64), FetchError> {
        let resp = match spec.kind {
            ProviderKind::Claude => {
                let mut headers = HeaderMap::new();
                headers.insert(USER_AGENT, HeaderValue::from_static("perch"));
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {}", cred.access))
                        .map_err(|_| FetchError::plain("invalid authorization header"))?,
                );
                headers.insert(
                    HeaderName::from_static("anthropic-beta"),
                    HeaderValue::from_static("oauth-2025-04-20"),
                );
                headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
                self.client
                    .get(&self.config.claude_url)
                    .headers(headers)
                    .send()
                    .await
                    .map_err(reqwest_err)?
            }
            ProviderKind::Chatgpt => {
                let Some(acct) = cred.account_id.as_deref() else {
                    return Err(FetchError::plain("no account id in pi's login"));
                };
                let mut headers = HeaderMap::new();
                headers.insert(USER_AGENT, HeaderValue::from_static("perch"));
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {}", cred.access))
                        .map_err(|_| FetchError::plain("invalid authorization header"))?,
                );
                headers.insert(
                    HeaderName::from_static("chatgpt-account-id"),
                    HeaderValue::from_str(acct)
                        .map_err(|_| FetchError::plain("invalid account id header"))?,
                );
                headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
                self.client
                    .get(&self.config.chatgpt_url)
                    .headers(headers)
                    .send()
                    .await
                    .map_err(reqwest_err)?
            }
            ProviderKind::Mistral => {
                let mut headers = HeaderMap::new();
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {}", cred.access))
                        .map_err(|_| FetchError::plain("invalid authorization header"))?,
                );
                headers.insert(USER_AGENT, HeaderValue::from_static("pi-mistral-vibe/1"));
                headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
                self.client
                    .get(&self.config.mistral_url)
                    .headers(headers)
                    .send()
                    .await
                    .map_err(reqwest_err)?
            }
        };

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_at = if status == 429 {
                let now = (self.config.clock)();
                resp.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| parse_retry_after(s, now))
            } else {
                None
            };
            let msg = if status == 401 || status == 403 {
                format!("not authorized ({status})")
            } else {
                format!("HTTP {status}")
            };
            return Err(FetchError { msg, retry_at });
        }

        let body: Value = resp
            .json()
            .await
            .map_err(|_| FetchError::plain("unexpected answer (not JSON)"))?;

        let now = (self.config.clock)();
        let parsed = match spec.kind {
            ProviderKind::Claude => parse_claude(&body),
            ProviderKind::Chatgpt => parse_chatgpt_at(&body, now),
            ProviderKind::Mistral => parse_mistral(&body).map_err(FetchError::plain)?,
        };

        if !parsed.has_any_reading() {
            return Err(FetchError::plain("no usage in the answer"));
        }

        Ok((parsed, now))
    }
}

struct FetchError {
    msg: String,
    retry_at: Option<u64>,
}

impl FetchError {
    fn plain(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            retry_at: None,
        }
    }
}

fn reqwest_err(e: reqwest::Error) -> FetchError {
    if e.is_timeout() {
        FetchError::plain("no answer")
    } else {
        // Never include URL/credentials from reqwest errors.
        FetchError::plain("request failed")
    }
}

fn parse_retry_after(header: &str, now_ms: u64) -> Option<u64> {
    let trimmed = header.trim();
    if perch_core::re!(r"^\d{1,10}$")
        .is_match(trimmed)
    {
        let secs: u64 = trimmed.parse().ok()?;
        return Some(now_ms.saturating_add(secs.saturating_mul(1000)));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        let ms = dt.timestamp_millis();
        return (ms > 0).then_some(ms as u64);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let ms = dt.timestamp_millis();
        return (ms > 0).then_some(ms as u64);
    }
    None
}

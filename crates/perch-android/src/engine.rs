//! The app's engine: one per process, owned by Rust. The Java shim calls `Engine::call(op, json)`
//! (through JNI) and gets JSON back; for OS services only Java can reach, the engine calls the
//! shim's `Host` (notifications, wake lock, PackageInstaller, the locale's clock format).

use crate::approval::{self, BlobSource, Req};
use crate::crypto;
use crate::http::{Http, HttpError, Kick, Request};
use crate::notify;
use crate::prefs::Prefs;
use crate::trust::{self, Loaded, TrustDoc};
use crate::util::{
    b64, form_encode, get_str, hex, html_escape, opt_bool, opt_long, opt_str, phone_code, quote,
    random_bytes, unb64, uri_parts, wipe,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// What only Android can do, called by the engine (any thread). Ops: `notify` (returns
/// `{enabled}`), `cancel`, `cancelChannel`, `status`, `wake`, `timeShort` (returns `{text}`), `canInstall`
/// (returns `{ok}`), `install` (returns `{error?}`), `note`, `log`.
pub trait Host: Send + Sync {
    fn call(&self, op: &str, arg: &Value) -> Value;
}

/// A host that does nothing (before the shim registered one).
pub struct NoHost;

impl Host for NoHost {
    fn call(&self, _: &str, _: &Value) -> Value {
        Value::Null
    }
}

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    })
}

#[derive(Debug, Clone)]
pub struct Config {
    pub files_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// The build's default server (res/values/strings.xml default_server).
    pub default_server: String,
    pub version_code: i64,
    pub version_name: String,
    /// `Build.MODEL + ", Android " + RELEASE` (ASCII: it also goes in a header).
    pub device: String,
}

pub(crate) enum Stage {
    Prompt { blob: Value },
    Sign { a: Vec<u8>, approved: bool },
    Deny,
}

pub(crate) struct Session {
    pub q: Req,
    pub stage: Stage,
    pub at: i64,
}

#[derive(Default)]
pub(crate) struct PushCtl {
    pub running: AtomicBool,
    pub alive: Mutex<bool>,
    pub kick: Kick,
    pub kicked: Mutex<bool>,
    pub wake: Condvar,
}

pub struct Engine {
    pub cfg: Config,
    pub(crate) prefs: Mutex<Prefs>,
    pub(crate) http: Http,
    pub(crate) host: Arc<dyn Host>,
    pub(crate) clock: Clock,
    sessions: Mutex<HashMap<String, Session>>,
    approving: Mutex<Option<(String, i64)>>,
    pub(crate) link: Mutex<String>,
    pub(crate) update: Mutex<String>,
    insets: Mutex<String>,
    pub(crate) in_front: AtomicI32,
    pub(crate) visible: AtomicBool,
    pub(crate) update_running: AtomicBool,
    pub(crate) push: PushCtl,
    pub(crate) share: Mutex<crate::share::Share>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// An approval flow left alone this long no longer blocks a new one.
const APPROVE_STALE_MS: i64 = 120_000;
const API_LIMIT: usize = 4 << 20;

impl Engine {
    pub fn new(
        cfg: Config,
        legacy: Option<&Value>,
        host: Arc<dyn Host>,
        http: Http,
        clock: Clock,
    ) -> Arc<Engine> {
        let prefs = Prefs::open(&cfg.files_dir, legacy);
        let e = Arc::new(Engine {
            cfg,
            prefs: Mutex::new(prefs),
            http,
            host,
            clock,
            sessions: Mutex::new(HashMap::new()),
            approving: Mutex::new(None),
            link: Mutex::new("not started".into()),
            update: Mutex::new(String::new()),
            insets: Mutex::new("{\"t\":0,\"b\":0,\"l\":0,\"r\":0,\"kb\":0}".into()),
            in_front: AtomicI32::new(0),
            visible: AtomicBool::new(false),
            update_running: AtomicBool::new(false),
            push: PushCtl::default(),
            share: Mutex::default(),
        });
        e.share_reset();
        e
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    pub fn server(&self) -> String {
        lock(&self.prefs).server(&self.cfg.default_server)
    }

    pub(crate) fn log(&self, msg: &str) {
        self.host.call("log", &json!({"msg": msg}));
    }

    pub fn prefs_snapshot(&self) -> crate::prefs::Data {
        lock(&self.prefs).d.clone()
    }

    pub fn link(&self) -> String {
        lock(&self.link).clone()
    }

    pub fn update_text(&self) -> String {
        lock(&self.update).clone()
    }

    // ----- HTTP ---------------------------------------------------------------------------

    /// `Api.call`: JSON to and from the server; `HTTP <code>: <error>` for 4xx/5xx.
    pub fn api(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let url = format!("{}{path}", self.server());
        let bytes = body.map(|b| b.to_string().into_bytes());
        let mut req = Request::new(method, &url, 30_000);
        if let Some(b) = &bytes {
            req.headers
                .push(("content-type", "application/json".into()));
            req.body = Some(b);
        }
        let resp = self.http.send(&req, None).map_err(|e| e.msg)?;
        let status = resp.status;
        let text = resp.bytes(API_LIMIT).map_err(|e| e.msg)?;
        let parsed: Result<Value, String> = if text.is_empty() {
            Ok(json!({}))
        } else {
            match serde_json::from_slice::<Value>(&text) {
                Ok(v @ Value::Object(_)) => Ok(v),
                Ok(_) => Err("response is not a JSON object".into()),
                Err(e) => Err(e.to_string()),
            }
        };
        if status >= 400 {
            // Deviation: the Java app reported the JSON parse error for a non-JSON error body;
            // the status is the useful part (and the 404 checks below rely on it).
            let err = parsed
                .as_ref()
                .map(|o| opt_str(o, "error", ""))
                .unwrap_or_default();
            return Err(format!("HTTP {status}: {err}"));
        }
        parsed
    }

    /// A raw GET of `path` (the updater's version.json and APK), 60 s read timeout.
    pub(crate) fn get_raw(&self, path: &str) -> Result<crate::http::Response, String> {
        let url = format!("{}{path}", self.server());
        let resp = self
            .http
            .send(&Request::new("GET", &url, 60_000), None)
            .map_err(|e| e.msg)?;
        if resp.status != 200 {
            return Err(format!("{path}: HTTP {}", resp.status));
        }
        Ok(resp)
    }

    /// A best-effort POST off the caller's thread (receipts, install reports).
    pub(crate) fn post_later(self: &Arc<Self>, path: String, body: Value, what: &'static str) {
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name(format!("perch-{what}"))
            .spawn(move || {
                if let Err(e) = me.api("POST", &path, Some(&body)) {
                    me.log(&format!("{what}: {e}"));
                }
            });
    }

    // ----- trust --------------------------------------------------------------------------

    pub fn phone_code(&self) -> Option<String> {
        let p = lock(&self.prefs);
        let (v, a) = (
            unb64(&p.d.phone_vault).ok()?,
            unb64(&p.d.phone_answer).ok()?,
        );
        (!v.is_empty() && !a.is_empty()).then(|| phone_code(&v, &a))
    }

    /// `Trust.load`: the current trust document, None if this phone is not enrolled yet.
    pub fn load_trust(&self) -> Result<Option<TrustDoc>, String> {
        let t = match self.api("GET", "api/vault/trust", None) {
            Ok(t) => t,
            Err(e) if e.contains("404") => return Ok(None),
            Err(e) => return Err(e),
        };
        let pinned = lock(&self.prefs).d.laptop_key.clone();
        match trust::load(&t, &pinned, self.phone_code().as_deref())? {
            Loaded::NotEnrolled => Ok(None),
            Loaded::Doc { doc, pin } => {
                if let Some(pin) = pin {
                    let mut p = lock(&self.prefs);
                    if p.d.laptop_key.is_empty() {
                        p.d.laptop_key = pin;
                        let _ = p.save();
                    }
                }
                Ok(Some(doc))
            }
        }
    }

    /// The blob a checked request opens (`Approve.blob` / `Trust.blob`).
    fn blob(&self, trust: Option<&TrustDoc>, src: BlobSource) -> Result<Value, String> {
        let (entry, attr) = match src {
            BlobSource::Test(bl) => return Ok(bl),
            BlobSource::Broker { blob, id, digest } => {
                let trust = trust
                    .ok_or("this phone is not enrolled yet (enroll from your trust authority)")?;
                let code = self.phone_code().ok_or("this phone has no keys yet")?;
                trust::check_broker_blob(trust, &blob, &code, &id, &digest, self.now())?;
                return Ok(blob);
            }
            BlobSource::Fetch { entry, attr } => (entry, attr),
        };
        let trust =
            trust.ok_or("this phone is not enrolled yet (enroll from your trust authority)")?;
        let bl = match self.api(
            "GET",
            &format!("api/vault/blob?path={}", form_encode(&entry)),
            None,
        ) {
            Err(e) if e.starts_with("HTTP 404") => {
                return Err("this entry is not on the phone yet: sync from your trust authority".into());
            }
            r => r?,
        };
        let code = self.phone_code().ok_or("this phone has no keys yet")?;
        trust::check_blob(trust, &bl, &code, &entry, attr, self.now())?;
        Ok(bl)
    }

    // ----- approvals ----------------------------------------------------------------------

    fn new_token() -> String {
        hex(&random_bytes::<16>())
    }

    fn end_approving(&self, token: &str) {
        let mut a = lock(&self.approving);
        if a.as_ref().is_some_and(|(t, _)| t == token) {
            *a = None;
        }
    }

    fn take_session(&self, token: &str) -> Option<Session> {
        let mut s = lock(&self.sessions);
        let now = self.now();
        s.retain(|_, v| now - v.at < 10 * 60_000);
        s.remove(token)
    }

    fn fetch_req(&self, id: &str) -> Result<Req, String> {
        Req::of(&self.api("GET", &format!("api/approvals/{id}"), None)?)
    }

    /// `Approve.approve` up to the prompt: loads and checks everything itself (the caller passes
    /// only an id). `{prompt: {token, wk, mgf, title, subtitle, description}}`, `{busy: true}` or
    /// `{say}`.
    pub fn approve_start(&self, id: &str) -> Value {
        let token = Self::new_token();
        {
            let mut a = lock(&self.approving);
            if a.as_ref()
                .is_some_and(|(_, at)| self.now() - at < APPROVE_STALE_MS)
            {
                return json!({"busy": true});
            }
            *a = Some((token.clone(), self.now()));
        }
        let r = (|| -> Result<Value, String> {
            let q = self.fetch_req(id)?;
            let trust = self.load_trust()?;
            let answered = lock(&self.prefs).answered(&q.id);
            let src = approval::precheck(&q, trust.as_ref(), self.now(), answered)?;
            let blob = self.blob(trust.as_ref(), src)?;
            let mut p = approval::prompt_texts(&q, &blob, trust.as_ref());
            p["token"] = token.clone().into();
            p["wk"] = get_str(&blob, "wk")?.into();
            p["mgf"] = lock(&self.prefs).mgf_spec().into();
            p["cancel"] = "Cancel".into();
            lock(&self.sessions).insert(
                token.clone(),
                Session {
                    q,
                    stage: Stage::Prompt { blob },
                    at: self.now(),
                },
            );
            Ok(p)
        })();
        match r {
            Ok(p) => json!({"prompt": p}),
            Err(e) => {
                self.end_approving(&token);
                json!({"say": format!("Cannot be approved: {e}")})
            }
        }
    }

    /// After the fingerprint: `k` = the blob key the Keystore unwrapped (wiped here). Opens the
    /// payload and builds the answer bytes for the shim to sign: `{token, sign}` or `{say}`.
    pub fn approve_unlocked(&self, token: &str, k: &mut [u8]) -> Value {
        let r = (|| -> Result<Value, String> {
            let s = self
                .take_session(token)
                .ok_or("this approval is no longer pending")?;
            let Stage::Prompt { blob } = &s.stage else {
                return Err("this approval is not at the prompt".into());
            };
            let payload = crypto::open_blob(k, blob)?;
            let value = approval::value_of(&s.q, &payload)?;
            let a = crypto::answer_bytes(&s.q.b, &s.q.id, Some(&value), self.now())?;
            let sign = b64(&a);
            lock(&self.sessions).insert(
                token.to_string(),
                Session {
                    q: s.q,
                    stage: Stage::Sign { a, approved: true },
                    at: self.now(),
                },
            );
            Ok(json!({"token": token, "sign": sign}))
        })();
        wipe(k);
        r.unwrap_or_else(|e| {
            self.end_approving(token);
            json!({"say": format!("Approval failed: {e}")})
        })
    }

    /// The prompt was cancelled or failed: the flow ends.
    pub fn approve_end(&self, token: &str) {
        self.take_session(token);
        self.end_approving(token);
    }

    /// `Deny`: loads the request for the confirmation (`{token, label}` or `{say}`).
    pub fn deny_start(&self, id: &str) -> Value {
        match self.fetch_req(id) {
            Ok(q) => {
                let token = Self::new_token();
                let label = q.deny_label();
                lock(&self.sessions).insert(
                    token.clone(),
                    Session {
                        q,
                        stage: Stage::Deny,
                        at: self.now(),
                    },
                );
                json!({"token": token, "label": label, "title": "Deny?", "confirm": "Deny", "back": "Back"})
            }
            Err(e) => json!({"say": format!("Cannot be denied: {e}")}),
        }
    }

    /// Confirmed: the deny bytes to sign (`{token, sign}` or `{say}`).
    pub fn deny_sign(&self, token: &str) -> Value {
        let Some(s) = self.take_session(token) else {
            return json!({"say": "Sending the answer failed: this request is no longer pending"});
        };
        match crypto::answer_bytes(&s.q.b, &s.q.id, None, self.now()) {
            Ok(a) => {
                let sign = b64(&a);
                lock(&self.sessions).insert(
                    token.to_string(),
                    Session {
                        q: s.q,
                        stage: Stage::Sign { a, approved: false },
                        at: self.now(),
                    },
                );
                json!({"token": token, "sign": sign})
            }
            Err(e) => json!({"say": format!("Sending the answer failed: {e}")}),
        }
    }

    /// `Approve.send` with the shim's signature (DER, base64) over the bytes: records the id
    /// (replay guard), posts the answer, removes the notification. Always `{say}`.
    pub fn answer_signed(&self, token: &str, sig: &str) -> Value {
        let r = (|| -> Result<String, String> {
            let s = self
                .take_session(token)
                .ok_or("this approval is no longer pending")?;
            let Stage::Sign { a, approved } = &s.stage else {
                return Err("nothing to send".into());
            };
            lock(&self.prefs)
                .mark_answered(&s.q.id, s.q.expires, self.now())
                .map_err(|e| format!("cannot record the answer: {e}"))?;
            self.api(
                "POST",
                &format!("api/approvals/{}/answer", s.q.id),
                Some(&crypto::answer_body(a, sig)),
            )?;
            self.host
                .call("cancel", &json!({"tag": format!("a:{}", s.q.id)}));
            Ok(approval::sent_message(&s.q, *approved))
        })();
        self.end_approving(token);
        match r {
            Ok(m) => json!({"say": m, "ok": true}),
            Err(e) => json!({"say": format!("Sending the answer failed: {e}")}),
        }
    }

    /// The approvals screen (`ApprovalsActivity.load` + `show`).
    pub fn approvals_view(&self, auto: Option<&str>) -> Value {
        let mut out = json!({"title": "Approvals"});
        let trust = match self.load_trust() {
            Ok(t) => {
                let line = lock(&self.prefs).d.vault_line.clone();
                if let (Some(t), false) = (&t, line.is_empty()) {
                    out["footer"] = format!("{line} · Laptop key {}", t.laptop_code).into();
                }
                t
            }
            Err(e) => {
                out["say"] = format!("Trust check failed: {e}").into();
                None
            }
        };
        let list = match self.api("GET", "api/approvals", None) {
            Ok(v) => match v.get("approvals") {
                Some(Value::Array(a)) => a.clone(),
                _ => {
                    out["say"] = "perch not reachable: No value for approvals".into();
                    return out;
                }
            },
            Err(e) => {
                out["say"] = format!("perch not reachable: {e}").into();
                return out;
            }
        };
        let now = self.now();
        let mut cards = Vec::new();
        let mut auto_hit = Value::Null;
        for ap in &list {
            // an unreadable request is not shown at all
            let Ok(q) = Req::of(ap) else { continue };
            let bad = if q.test() {
                None
            } else {
                trust::check_request(trust.as_ref(), &q.r, &q.b, &q.sig)
                    .and_then(|()| {
                        if q.broker() {
                            let t = trust.as_ref().ok_or_else(|| {
                                "this phone is not enrolled yet (enroll from your trust authority)".to_string()
                            })?;
                            let code = self
                                .phone_code()
                                .ok_or_else(|| "this phone has no keys yet".to_string())?;
                            let bl = q
                                .r
                                .get("blob")
                                .filter(|v| v.is_object())
                                .ok_or_else(|| "broker request missing challenge blob".to_string())?;
                            trust::check_broker_blob(t, bl, &code, &q.id, &opt_str(&q.r, "digest", ""), now)
                        } else {
                            Ok(())
                        }
                    })
                    .err()
            };
            if auto == Some(q.id.as_str()) && bad.is_none() {
                auto_hit = q.id.clone().into();
            }
            cards.push(approval::card(&q, trust.as_ref(), bad.as_deref(), now));
        }
        out["count"] = if cards.is_empty() {
            String::new()
        } else {
            format!("{} open", cards.len())
        }
        .into();
        if cards.is_empty() {
            out["empty"] = approval::empty_view();
        }
        out["cards"] = cards.into();
        out["auto"] = auto_hit;
        out
    }

    // ----- phone keys ---------------------------------------------------------------------

    /// First step of `ApprovalsActivity.keys`: what the shim has to do with the Keystore.
    pub fn keys_plan(&self, ready: bool, can_auth: bool) -> Value {
        if ready {
            json!({"action": "post"})
        } else if !can_auth {
            json!({"line": "No fingerprint set up on this phone: approvals need one."})
        } else {
            let challenge = b64(&random_bytes::<32>());
            let mut p = lock(&self.prefs);
            p.d.challenge = challenge.clone();
            let _ = p.save();
            json!({"action": "create", "challenge": challenge})
        }
    }

    /// The keys were created (StrongBox or TEE); their vault key lists no MGF1 digest (sha1).
    pub fn keys_created(&self, strongbox: bool) {
        let mut p = lock(&self.prefs);
        p.d.strongbox = strongbox;
        p.d.vault_mgf_spec = "sha1".into();
        let _ = p.save();
    }

    /// The Keystore's public keys (SPKI, base64): the phone code is computed from them.
    pub fn remember_phone_keys(&self, k: &Value) {
        let (Ok(vault), Ok(answer)) = (get_str(k, "vault"), get_str(k, "answer")) else {
            return;
        };
        let mut p = lock(&self.prefs);
        if p.d.phone_vault != vault || p.d.phone_answer != answer {
            p.d.phone_vault = vault;
            p.d.phone_answer = answer;
            let _ = p.save();
        }
    }

    /// The phone's public keys (+ attestation chains): remembers them, hands them to perch once
    /// per key pair, returns the status line.
    pub fn keys_post(&self, k: &Value) -> Value {
        let r = (|| -> Result<String, String> {
            let vault = get_str(k, "vault")?;
            let answer = get_str(k, "answer")?;
            self.remember_phone_keys(k);
            let code = self.phone_code().ok_or("bad public keys")?;
            let (strongbox, challenge, posted) = {
                let p = lock(&self.prefs);
                (
                    p.d.strongbox,
                    p.d.challenge.clone(),
                    p.d.keys_posted.clone(),
                )
            };
            let info = json!({
                "vault": vault, "answer": answer,
                "vaultChain": k.get("vaultChain").cloned().unwrap_or(json!([])),
                "answerChain": k.get("answerChain").cloned().unwrap_or(json!([])),
                "strongbox": strongbox,
                // Android Keystore applies MGF1-SHA1 whatever the spec says: senders use it.
                "mgf1": "sha1",
                "challenge": challenge,
                "device": opt_str(k, "device", ""),
            });
            if code != posted {
                self.api("POST", "api/vault/phone", Some(&info))?;
                let mut p = lock(&self.prefs);
                p.d.keys_posted = code.clone();
                let _ = p.save();
            }
            let line = format!(
                "Phone key {code} · {}",
                if strongbox {
                    "StrongBox"
                } else {
                    "TEE (no StrongBox)"
                }
            );
            let mut p = lock(&self.prefs);
            p.d.vault_line = line.clone();
            let _ = p.save();
            Ok(line)
        })();
        json!({"line": r.unwrap_or_else(|e| format!("Key setup failed: {e}"))})
    }

    // ----- screens, WebView bridge --------------------------------------------------------

    /// The settings screen's state lines.
    pub fn settings_state(&self, battery_exempt: bool) -> String {
        let line = lock(&self.prefs).d.vault_line.clone();
        let update = self.update_text();
        format!(
            "Link: {}\nBattery exemption: {}{}\nApp: {} ({}){}",
            self.link(),
            if battery_exempt {
                "yes"
            } else {
                "NO (notifications will be late)"
            },
            if line.is_empty() {
                String::new()
            } else {
                format!("\n{line}")
            },
            self.cfg.version_name,
            self.cfg.version_code,
            if update.is_empty() {
                String::new()
            } else {
                format!("\n{update}")
            },
        )
    }

    /// "Save and connect": only an https:// address.
    pub fn set_server(&self, url: &str) -> Result<(), String> {
        let s = url.trim();
        if !s.starts_with("https://") {
            return Err("must start with https://".into());
        }
        lock(&self.prefs).set_server(s);
        Ok(())
    }

    /// `perchApp.version()`.
    pub fn version_json(&self) -> String {
        json!({"name": self.cfg.version_name, "code": self.cfg.version_code, "update": self.update_text(), "link": self.link()}).to_string()
    }

    /// `MainActivity.sameServer`: https, same host, same (explicit) port as the server.
    pub fn same_server(&self, url: &str) -> bool {
        let (scheme, host, port) = uri_parts(url);
        let (_, shost, sport) = uri_parts(&self.server());
        scheme == "https" && shost.is_some() && shost == host && sport == port
    }

    /// Where a link the WebView wants to open goes: "web", "settings" or "external".
    pub fn route(&self, url: &str) -> &'static str {
        if self.same_server(url) {
            "web"
        } else if uri_parts(url).0 == "perch-app" {
            "settings"
        } else {
            "external"
        }
    }

    /// The server, or the in-app link of the notification that opened the app.
    pub fn target(&self, link: Option<&str>) -> String {
        let base = self.server();
        match link {
            Some(l) if l.starts_with('/') => format!("{base}{}", &l[1..]),
            _ => base,
        }
    }

    /// A notification tapped while the app runs: a hash route in place, else a page load.
    pub fn intent_link(&self, link: &str) -> Value {
        if let Some(rest) = link.strip_prefix('/').filter(|r| r.starts_with('#')) {
            json!({"js": format!("location.hash={}", quote(rest))})
        } else if !link.is_empty() {
            json!({"load": self.target(Some(link))})
        } else {
            json!({})
        }
    }

    /// The page shown when the dashboard does not load. Deviation: the server address is fully
    /// HTML-escaped (the Java app escaped only '<').
    pub fn error_page(&self, description: &str) -> String {
        let server = self.server();
        format!(
            "<html><body style='background:#0b0d10;color:#ddd;font:16px sans-serif;padding:24px'><h3>perch is not reachable</h3><p>{}</p><p>{}</p><p><a style='color:#f5c451' href='{}'>Try again</a> · <a style='color:#f5c451' href='perch-app://settings'>Settings</a></p></body></html>",
            html_escape(description),
            html_escape(&server),
            html_escape(&server)
        )
    }

    /// `Insets.forward`: system bars + cutout and keyboard in CSS px; returns the JS to push.
    pub fn set_insets(&self, v: &Value) -> Value {
        let d = v
            .get("density")
            .and_then(Value::as_f64)
            .filter(|d| *d > 0.0)
            .unwrap_or(1.0);
        let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0) / d;
        let css = format!(
            "{{\"t\":{:.1},\"b\":{:.1},\"l\":{:.1},\"r\":{:.1},\"kb\":{:.1}}}",
            f("t"),
            f("b"),
            f("l"),
            f("r"),
            f("kb")
        );
        *lock(&self.insets) = css.clone();
        json!({"css": css, "js": self.insets_js()})
    }

    pub fn insets_css(&self) -> String {
        lock(&self.insets).clone()
    }

    pub fn insets_js(&self) -> String {
        format!(
            "window.perchInsets&&window.perchInsets({})",
            self.insets_css()
        )
    }

    /// An approval's outcome, to the page's card.
    pub fn approval_result_js(id: &str, msg: &str) -> String {
        format!(
            "window.perchApprovalResult&&perchApprovalResult({},{})",
            quote(id),
            quote(msg)
        )
    }

    // ----- the dispatcher -----------------------------------------------------------------

    /// One shim request. Unknown ops and panics come back as `{error}`.
    pub fn call(self: &Arc<Self>, op: &str, a: &Value) -> Value {
        let s = |k: &str| opt_str(a, k, "");
        match op {
            "server" => json!({"server": self.server()}),
            "pushWanted" => json!({"wanted": !self.server().is_empty()}),
            "setServer" => match self.set_server(&s("url")) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"error": e}),
            },
            "settingsState" => json!({"text": self.settings_state(opt_bool(a, "batteryExempt"))}),
            "version" => json!({"json": self.version_json()}),
            "link" => json!({"link": self.link()}),
            "update" => json!({"update": self.update_text()}),
            "route" => json!({"route": self.route(&s("url"))}),
            "sameServer" => json!({"same": self.same_server(&s("url"))}),
            "target" => json!({"url": self.target(a.get("link").and_then(Value::as_str))}),
            "intentLink" => self.intent_link(&s("link")),
            "share" => self.share_add(a),
            "shareTake" => json!({"json": self.share_take()}),
            "shareFile" => self.share_file(&s("url")),
            "errorPage" => json!({"html": self.error_page(&s("description"))}),
            "insets" => self.set_insets(a),
            "insetsCss" => json!({"css": self.insets_css()}),
            "insetsJs" => json!({"js": self.insets_js()}),
            "approvalResultJs" => json!({"js": Self::approval_result_js(&s("id"), &s("msg"))}),
            "openScreen" => json!({"screen": match s("screen").as_str() {
                "approvals" => "approvals",
                "notifications" => "notifications",
                "battery" => "battery",
                _ => "settings",
            }}),
            "keyError" => json!({"say": if opt_bool(a, "invalidated") {
                "Phone key invalidated (a fingerprint was added or removed): re-enroll this phone from your trust authority".to_string()
            } else {
                format!("Phone key error: {}", s("error"))
            }}),
            "front" => {
                self.in_front
                    .fetch_add(opt_long(a, "delta", 0) as i32, Ordering::SeqCst);
                json!({})
            }
            "visible" => {
                let vis = opt_bool(a, "visible");
                self.visible.store(vis, Ordering::SeqCst);
                if vis {
                    self.host
                        .call("cancelChannel", &json!({"channel": notify::CH_BOSS}));
                }
                json!({})
            }
            "channels" => json!({"channels": notify::channels()}),
            "statusText" => notify::status_spec(&s("link")),
            "pushStart" => {
                self.push_start();
                json!({})
            }
            "pushStop" => {
                self.push_stop();
                json!({})
            }
            "pushKick" => {
                self.push_kick();
                json!({})
            }
            "updateCheck" => {
                self.update_check(opt_bool(a, "now"), opt_bool(a, "evenInFront"));
                json!({})
            }
            "installResult" => self.install_result(
                opt_long(a, "status", 1),
                &opt_str(a, "message", "null"),
                opt_bool(a, "hasConfirm"),
            ),
            "approvalsView" => self.approvals_view(a.get("auto").and_then(Value::as_str)),
            "approveStart" => self.approve_start(&s("id")),
            "approveEnd" => {
                self.approve_end(&s("token"));
                json!({})
            }
            "approveFailed" => {
                self.approve_end(&s("token"));
                json!({"say": format!("Approval failed: {}", s("error"))})
            }
            "answerFailed" => {
                self.approve_end(&s("token"));
                json!({"say": format!("Sending the answer failed: {}", s("error"))})
            }
            "denyStart" => self.deny_start(&s("id")),
            "denySign" => self.deny_sign(&s("token")),
            "answerSigned" => self.answer_signed(&s("token"), &s("sig")),
            "keysPlan" => self.keys_plan(opt_bool(a, "ready"), opt_bool(a, "canAuth")),
            "keysCreated" => {
                self.keys_created(opt_bool(a, "strongbox"));
                json!({})
            }
            "keysPost" => self.keys_post(a),
            "keysFailed" => json!({"line": format!("Key setup failed: {}", s("error"))}),
            "mgfSpec" => json!({"mgf": lock(&self.prefs).mgf_spec()}),
            _ => json!({"error": format!("unknown op {op}")}),
        }
    }
}

/// The reason line of a failed push connection (`PushService.reason`).
pub(crate) fn reason(e: &HttpError) -> String {
    if e.msg.is_empty() {
        e.kind.to_string()
    } else {
        format!("{}: {}", e.kind, crate::util::take_chars(&e.msg, 80))
    }
}

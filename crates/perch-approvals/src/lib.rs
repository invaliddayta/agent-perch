//! End-to-end signed and encrypted approval relay between external approval daemons and approvers
//! (companion Android app, desktop/web client).
//!
//! Capabilities:
//! - End-to-end signed/encrypted request queue (`PERCH_HOME/approvals/<id>.json`), idempotent queue,
//!   first-answer-wins, withdraw, notified receipts (last 5), long-poll up to 60 s via
//!   `tokio::sync::Notify`, expiry/worker-end/24 h prune in `check_approvals`.
//! - Phone keys (`vault/phone.json`), laptop-pinned P-256 ECDSA SPKI/DER trust document
//!   (`vault/trust.json`), and signed per-entry blobs (`vault/blobs.json`) with catastrophic
//!   shrink protection on `replace`.
//! - Human-readable `grants()` phrasing (`desktop-unlock`, `T.unlock`, TOTP, plain).
//! - Active leases per host + persistent `leases-revoked.json` revocations surviving restarts,
//!   immune to empty/cross-host posts, with 3-minute stale detection.

use base64::alphabet::STANDARD;
use base64::engine::general_purpose::GeneralPurposeConfig;
use base64::engine::{DecodePaddingMode, GeneralPurpose};
use base64::Engine as _;
use ecdsa::signature::Verifier as _;
use p256::ecdsa::{DerSignature, VerifyingKey};
use p256::pkcs8::DecodePublicKey as _;
use perch_core::fs_util::{now_ms, read_json, write_json};
use perch_core::paths::Paths;
use perch_core::store::live_status;
use perch_types::{
    Approval, ApprovalAnswer, ApprovalNotified, ApprovalState, Lease, NotifyKind,
    PendingApprovalSummary,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;

pub const DEFAULT_TTL_MS: u64 = 4 * 3_600_000;
pub const MIN_TTL_MS: u64 = 60_000;
pub const MAX_TTL_MS: u64 = 12 * 3_600_000;
pub const KEEP_ENDED_MS: u64 = 24 * 3_600_000;
pub const LEASE_STALE_MS: u64 = 3 * 60_000;
/// Notification text for a request the phone cannot answer (no blob for its entry yet).
pub const LAPTOP_ONLY_HINT: &str = "not on the phone yet: approve it in the laptop dialog";

/// Payload emitted to the notification callback when an approval opens or closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifySpec {
    pub kind: NotifyKind,
    pub tag: String,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

pub type NotifyCallback = Arc<dyn Fn(NotifySpec) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetLeasesResult {
    pub revoke: Vec<String>,
    pub changed: bool,
}

#[derive(Debug, Clone)]
struct HostLeases {
    at: u64,
    list: Vec<Lease>,
}

pub struct ApprovalStore {
    paths: Paths,
    notify: Option<NotifyCallback>,
    waiters: Mutex<HashMap<String, Arc<Notify>>>,
    leases: Mutex<HashMap<String, HostLeases>>,
    revoked: Mutex<Option<HashMap<String, u64>>>,
}

fn host_re() -> &'static Regex {
    perch_core::re!(r"^[a-z0-9][a-z0-9-]{0,39}$")
}

fn is_valid_id(id: &str) -> bool {
    perch_core::re!(r"^[A-Za-z0-9_-]{8,64}$").is_match(id)
}

fn is_valid_b64_str(v: Option<&Value>, max_len: usize) -> Option<&str> {
    let s = v?.as_str()?;
    if s.len() <= max_len && perch_core::re!(r"^[A-Za-z0-9+/=_-]*$").is_match(s) {
        Some(s)
    } else {
        None
    }
}

/// Lenient base64 decoder matching Node's `Buffer.from(s, "base64")` for validated `B64_RE` strings
/// (handles standard and URL-safe alphabets with or without `=` padding).
fn decode_b64(s: &str) -> Option<Vec<u8>> {
    static ENGINE: OnceLock<GeneralPurpose> = OnceLock::new();
    let engine = ENGINE.get_or_init(|| {
        GeneralPurpose::new(
            &STANDARD,
            GeneralPurposeConfig::new()
                .with_decode_allow_trailing_bits(true)
                .with_decode_padding_mode(DecodePaddingMode::Indifferent),
        )
    });
    let normalized: String = s
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    engine.decode(normalized.as_bytes()).ok()
}

/// Verify ASN.1 DER ECDSA P-256 signature (SHA-256) over `msg` against a base64-encoded DER SPKI key.
pub fn verify_p256_der(spki_b64: &str, msg: &[u8], sig_b64: &str) -> bool {
    let Some(spki_bytes) = decode_b64(spki_b64) else {
        return false;
    };
    let Some(sig_bytes) = decode_b64(sig_b64) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_public_key_der(&spki_bytes) else {
        return false;
    };
    let Ok(sig) = DerSignature::try_from(sig_bytes.as_slice()) else {
        return false;
    };
    vk.verify(msg, &sig).is_ok()
}

fn state_name(s: ApprovalState) -> &'static str {
    match s {
        ApprovalState::Open => "open",
        ApprovalState::Approved => "approved",
        ApprovalState::Denied => "denied",
        ApprovalState::Withdrawn => "withdrawn",
        ApprovalState::Expired => "expired",
    }
}

fn js_string_or(v: Option<&Value>, default: &str) -> String {
    match v {
        None | Some(Value::Null) => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

impl ApprovalStore {
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            notify: None,
            waiters: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            revoked: Mutex::new(None),
        }
    }

    pub fn with_notify(paths: Paths, notify: NotifyCallback) -> Self {
        Self {
            paths,
            notify: Some(notify),
            waiters: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            revoked: Mutex::new(None),
        }
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    fn approval_path(&self, id: &str) -> PathBuf {
        self.paths.approvals().join(format!("{id}.json"))
    }

    fn phone_file(&self) -> PathBuf {
        self.paths.vault().join("phone.json")
    }

    fn trust_file(&self) -> PathBuf {
        self.paths.vault().join("trust.json")
    }

    fn blobs_file(&self) -> PathBuf {
        self.paths.vault().join("blobs.json")
    }

    fn emit(&self, spec: NotifySpec) {
        if let Some(cb) = &self.notify {
            cb(spec);
        }
    }

    fn wake(&self, id: &str) {
        let notify = self.waiters.lock().unwrap().remove(id);
        if let Some(n) = notify {
            n.notify_waiters();
        }
    }

    fn get_or_create_waiter(&self, id: &str) -> Arc<Notify> {
        let mut map = self.waiters.lock().unwrap();
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    fn end(
        &self,
        mut a: Approval,
        state: ApprovalState,
        answer: Option<ApprovalAnswer>,
    ) -> Approval {
        a.state = state;
        a.ended = Some(now_ms());
        a.answer = answer;
        let _ = write_json(&self.approval_path(&a.id), &a);
        self.emit(NotifySpec {
            kind: NotifyKind::Closed,
            tag: format!("a:{}", a.id),
            title: String::new(),
            body: String::new(),
            link: None,
            worker: None,
        });
        self.wake(&a.id);
        a
    }

    pub fn list_approvals(&self, all: bool) -> Vec<Approval> {
        let Ok(rd) = fs::read_dir(self.paths.approvals()) else {
            return Vec::new();
        };
        let mut out: Vec<Approval> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".json") {
                    return None;
                }
                read_json::<Approval>(&e.path())
            })
            .filter(|a| all || a.state == ApprovalState::Open)
            .collect();
        out.sort_by_key(|a| a.created);
        out
    }

    /// Dashboard snapshot view of open approvals (matches `web/server.ts`).
    pub fn pending_summaries(&self) -> Vec<PendingApprovalSummary> {
        self.list_approvals(false)
            .into_iter()
            .map(|a| {
                let r = &a.req;
                let s = |k: &str| {
                    r.get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                let attr = s("attr");
                PendingApprovalSummary {
                    id: a.id,
                    worker: s("worker"),
                    host: s("host"),
                    entry: s("entry"),
                    attr: if attr.is_empty() {
                        "password".to_string()
                    } else {
                        attr
                    },
                    purpose: s("purpose"),
                    created: a.created,
                    expires: a.expires,
                    test: if r.get("test") == Some(&Value::Bool(true)) {
                        Some(true)
                    } else {
                        None
                    },
                    kind: match r.get("kind").and_then(|v| v.as_str()) {
                        Some("desktop-unlock") => Some("desktop-unlock".to_string()),
                        Some("broker") => Some("broker".to_string()),
                        _ => None,
                    },
                    laptop_only: (!self.on_phone(r)).then_some(true),
                    grants: self.grants(r),
                }
            })
            .collect()
    }

    /// Expire, withdraw for ended workers, drop old ended ones (> 24 h).
    pub fn check_approvals(&self) {
        self.check_approvals_at(now_ms());
    }

    pub fn check_approvals_at(&self, now: u64) {
        for a in self.list_approvals(true) {
            if a.state != ApprovalState::Open {
                if let Some(ended) = a.ended
                    && now.saturating_sub(ended) > KEEP_ENDED_MS
                {
                    let _ = fs::remove_file(self.approval_path(&a.id));
                }
                continue;
            }
            if now > a.expires {
                self.end(a, ApprovalState::Expired, None);
                continue;
            }
            if let Some(w) = a
                .req
                .get("worker")
                .and_then(|v| v.as_str())
                .filter(|w| !w.is_empty())
                && let Some(s) = live_status(&self.paths, w)
                && s.state.is_terminal()
            {
                self.end(a, ApprovalState::Withdrawn, None);
            }
        }
    }

    pub fn queue(&self, body: &Value) -> Result<Approval, String> {
        let b = is_valid_b64_str(body.get("b"), 64 << 10)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "b and sig: base64".to_string())?;
        let sig = is_valid_b64_str(body.get("sig"), 4096)
            .ok_or_else(|| "b and sig: base64".to_string())?;

        let raw_bytes = decode_b64(b).ok_or_else(|| "b is not base64 JSON".to_string())?;
        let raw_str =
            String::from_utf8(raw_bytes).map_err(|_| "b is not base64 JSON".to_string())?;
        let parsed: Value =
            serde_json::from_str(&raw_str).map_err(|_| "b is not base64 JSON".to_string())?;
        let req = match parsed {
            Value::Object(map) => map,
            _ => return Err("request id: 8-64 of A-Z a-z 0-9 _ -".to_string()),
        };

        let id = js_string_or(req.get("id"), "");
        if !is_valid_id(&id) {
            return Err("request id: 8-64 of A-Z a-z 0-9 _ -".to_string());
        }

        if let Some(old) = read_json::<Approval>(&self.approval_path(&id)) {
            return if old.b == b {
                Ok(old)
            } else {
                Err("id already used".to_string())
            };
        }

        let raw_ttl = body.get("ttl").and_then(|v| {
            if let Some(n) = v.as_f64() {
                Some(n)
            } else if let Some(s) = v.as_str() {
                s.trim().parse::<f64>().ok()
            } else {
                None
            }
        });
        let ttl = match raw_ttl {
            Some(n) if n.is_finite() && n != 0.0 => {
                n.clamp(MIN_TTL_MS as f64, MAX_TTL_MS as f64) as u64
            }
            _ => DEFAULT_TTL_MS,
        };

        let created = now_ms();
        let a = Approval {
            id: id.clone(),
            b: b.to_string(),
            sig: sig.to_string(),
            req,
            created,
            expires: created.saturating_add(ttl),
            state: ApprovalState::Open,
            ended: None,
            answer: None,
            notified: None,
        };

        fs::create_dir_all(self.paths.approvals()).map_err(|e| e.to_string())?;
        write_json(&self.approval_path(&id), &a).map_err(|e| e.to_string())?;
        self.supersede(&a);

        let worker_s = a.req.get("worker").filter(|v| js_truthy(Some(v)));
        let host_s = a.req.get("host").filter(|v| js_truthy(Some(v)));
        let who = match (worker_s, host_s) {
            (Some(v), _) => js_string_or(Some(v), "An agent"),
            (None, Some(v)) => js_string_or(Some(v), "An agent"),
            (None, None) => "An agent".to_string(),
        };
        let mut purpose = truncate_chars(&js_string_or(a.req.get("purpose"), ""), 160);
        if !self.on_phone(&a.req) {
            purpose = format!("{LAPTOP_ONLY_HINT} · {purpose}");
        }
        self.emit(NotifySpec {
            kind: NotifyKind::Approval,
            tag: format!("a:{id}"),
            title: format!("{who} {}", self.grants(&a.req)),
            body: purpose,
            link: Some("approvals".to_string()),
            worker: None,
        });

        Ok(a)
    }

    /// A new request replaces the same requester's older open ones for the same entry and kind
    /// (daemons keep one open request per task, entry and kind; an older one is left over from a
    /// daemon that restarted or lost it). Requests without a session or worker are never matched.
    fn supersede(&self, new: &Approval) {
        let key = |r: &Map<String, Value>| {
            let who = ["session", "worker"]
                .iter()
                .map(|k| js_string_or(r.get(*k), ""))
                .find(|s| !s.is_empty())?;
            let f = |k: &str| js_string_or(r.get(k), "");
            Some((f("host"), who, f("entry"), f("kind")))
        };
        let Some(k) = key(&new.req) else { return };
        for old in self.list_approvals(false) {
            if old.id != new.id && old.created <= new.created && key(&old.req).as_ref() == Some(&k) {
                self.end(old, ApprovalState::Withdrawn, None);
            }
        }
    }

    pub fn answer(&self, id: &str, body: &Value) -> Result<Approval, String> {
        let a = if is_valid_id(id) {
            read_json::<Approval>(&self.approval_path(id))
        } else {
            None
        }
        .ok_or_else(|| "no such request".to_string())?;

        if a.state != ApprovalState::Open {
            return Err(format!("request is {}", state_name(a.state)));
        }

        let ans_b64 = is_valid_b64_str(body.get("a"), 64 << 10)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "a, sig: base64; by: phone|laptop".to_string())?;
        let sig = is_valid_b64_str(body.get("sig"), 4096)
            .ok_or_else(|| "a, sig: base64; by: phone|laptop".to_string())?;
        let by = body
            .get("by")
            .and_then(|v| v.as_str())
            .filter(|s| matches!(*s, "phone" | "laptop"))
            .ok_or_else(|| "a, sig: base64; by: phone|laptop".to_string())?;

        let decision = decode_b64(ans_b64)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| {
                v.get("decision")
                    .and_then(|d| d.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();

        let state = if decision == "approve" {
            ApprovalState::Approved
        } else {
            ApprovalState::Denied
        };
        Ok(self.end(
            a,
            state,
            Some(ApprovalAnswer {
                a: ans_b64.to_string(),
                sig: sig.to_string(),
                by: by.to_string(),
                at: now_ms(),
            }),
        ))
    }

    /// Record the phone's delivery receipt (keeps last 5 entries).
    pub fn notified(&self, id: &str, body: &Value) -> Result<Approval, String> {
        let mut a = if is_valid_id(id) {
            read_json::<Approval>(&self.approval_path(id))
        } else {
            None
        }
        .ok_or_else(|| "no such request".to_string())?;

        let by = truncate_chars(&js_string_or(body.get("by"), "?"), 20);
        let shown = body.get("shown").and_then(|v| v.as_bool()) != Some(false);
        let rec = ApprovalNotified {
            by,
            shown,
            at: now_ms(),
        };
        let mut list = a.notified.take().unwrap_or_default();
        list.push(rec);
        if list.len() > 5 {
            let drop_n = list.len() - 5;
            list.drain(0..drop_n);
        }
        a.notified = Some(list);
        write_json(&self.approval_path(id), &a).map_err(|e| e.to_string())?;
        Ok(a)
    }

    pub fn withdraw(&self, id: &str) -> Result<Approval, String> {
        let a = if is_valid_id(id) {
            read_json::<Approval>(&self.approval_path(id))
        } else {
            None
        }
        .ok_or_else(|| "no such request".to_string())?;

        if a.state == ApprovalState::Open {
            Ok(self.end(a, ApprovalState::Withdrawn, None))
        } else {
            Ok(a)
        }
    }

    /// Get one approval; with `wait_secs > 0` and the request still open, long-polls up to
    /// `min(wait_secs, 60)` seconds until its state changes.
    pub async fn get_approval(&self, id: &str, wait_secs: f64) -> Option<Approval> {
        if !is_valid_id(id) {
            return None;
        }
        let a = read_json::<Approval>(&self.approval_path(id))?;
        if a.state != ApprovalState::Open || !wait_secs.is_finite() || wait_secs <= 0.0 {
            return Some(a);
        }
        let waiter = self.get_or_create_waiter(id);
        let notified = waiter.notified();
        tokio::pin!(notified);
        // Register waiter before re-checking disk to eliminate lost-wakeup races.
        notified.as_mut().enable();
        if let Some(cur) = read_json::<Approval>(&self.approval_path(id))
            && cur.state != ApprovalState::Open
        {
            return Some(cur);
        }
        let dur = Duration::from_secs_f64(wait_secs.min(60.0));
        let _ = tokio::time::timeout(dur, notified).await;
        read_json::<Approval>(&self.approval_path(id))
    }

    // ------------------------------------------------------------------ phone keys, trust & blobs

    pub fn phone_keys(&self) -> Option<Value> {
        let f = self.phone_file();
        if f.exists() {
            read_json(&f)
        } else {
            None
        }
    }

    pub fn set_phone_keys(&self, body: &Value) -> Result<(), String> {
        let vault = is_valid_b64_str(body.get("vault"), 4096)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "vault and answer: base64 public keys".to_string())?;
        let answer = is_valid_b64_str(body.get("answer"), 4096)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "vault and answer: base64 public keys".to_string())?;

        let check_chain = |v: Option<&Value>| -> Result<Vec<Value>, String> {
            match v {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(arr))
                    if arr.len() <= 8
                        && arr
                            .iter()
                            .all(|x| is_valid_b64_str(Some(x), 16 << 10).is_some()) =>
                {
                    Ok(arr.clone())
                }
                _ => Err("chains: arrays of base64 certificates".to_string()),
            }
        };

        let vault_chain = check_chain(body.get("vaultChain"))?;
        let answer_chain = check_chain(body.get("answerChain"))?;
        let strongbox = js_truthy(body.get("strongbox"));
        let mgf1 = if body.get("mgf1").and_then(|v| v.as_str()) == Some("sha256") {
            "sha256"
        } else {
            "sha1"
        };
        let challenge = is_valid_b64_str(body.get("challenge"), 128).unwrap_or("");
        let device = truncate_chars(&js_string_or(body.get("device"), ""), 80);

        fs::create_dir_all(self.paths.vault()).map_err(|e| e.to_string())?;
        write_json(
            &self.phone_file(),
            &json!({
                "vault": vault,
                "answer": answer,
                "vaultChain": vault_chain,
                "answerChain": answer_chain,
                "strongbox": strongbox,
                "mgf1": mgf1,
                "challenge": challenge,
                "device": device,
                "at": now_ms(),
            }),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn trust(&self) -> Option<Value> {
        let f = self.trust_file();
        if f.exists() {
            read_json(&f)
        } else {
            None
        }
    }

    fn trust_doc(&self) -> Option<Value> {
        let t_b64 = self.trust()?.get("t")?.as_str()?.to_string();
        let bytes = decode_b64(&t_b64)?;
        serde_json::from_slice(&bytes).ok()
    }

    fn laptop_key(&self) -> Option<String> {
        self.trust_doc()?
            .get("laptop")?
            .as_str()
            .map(str::to_string)
    }

    pub fn set_trust(&self, body: &Value) -> Result<(), String> {
        let t = is_valid_b64_str(body.get("t"), 16 << 10)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "t and sig: base64".to_string())?;
        let sig = is_valid_b64_str(body.get("sig"), 4096)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "t and sig: base64".to_string())?;

        let raw_bytes = decode_b64(t).ok_or_else(|| "t: base64 JSON".to_string())?;
        let doc: Value =
            serde_json::from_slice(&raw_bytes).map_err(|_| "t: base64 JSON".to_string())?;

        let laptop = doc
            .get("laptop")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "trust document not signed by the laptop key it names".to_string())?;
        if !verify_p256_der(laptop, &raw_bytes, sig) {
            return Err("trust document not signed by the laptop key it names".to_string());
        }

        if let Some(pinned) = self.laptop_key() {
            let force = body.get("force") == Some(&Value::Bool(true));
            if pinned != laptop && !force {
                return Err(
                    "another laptop key than the enrolled one (force to replace)".to_string(),
                );
            }
        }

        fs::create_dir_all(self.paths.vault()).map_err(|e| e.to_string())?;
        write_json(
            &self.trust_file(),
            &json!({
                "t": t,
                "sig": sig,
                "at": now_ms(),
            }),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn is_valid_blob(v: &Value) -> bool {
        let Some(obj) = v.as_object() else {
            return false;
        };
        ["h", "nonce", "ct", "wk", "sig"].iter().all(|k| {
            is_valid_b64_str(obj.get(*k), 32 << 10)
                .filter(|s| !s.is_empty())
                .is_some()
        })
    }

    pub fn set_blobs(&self, body: &Value) -> Result<(), String> {
        let blobs = body
            .get("blobs")
            .and_then(|v| v.as_object())
            .ok_or_else(|| "blobs: {path: blob}".to_string())?;

        if blobs.len() > 2000
            || blobs
                .iter()
                .any(|(p, b)| p.len() > 300 || !Self::is_valid_blob(b))
        {
            return Err("each blob: {h, nonce, ct, wk, sig} base64".to_string());
        }

        let key = self
            .laptop_key()
            .ok_or_else(|| "no trust document yet (enroll a trust authority)".to_string())?;

        for (p, b) in blobs {
            let obj = b.as_object().unwrap();
            let mut msg = Vec::new();
            for field in ["h", "nonce", "ct", "wk"] {
                let s = obj.get(field).and_then(|v| v.as_str()).unwrap();
                let Some(part) = decode_b64(s) else {
                    return Err(format!("blob for {p} not signed by the enrolled laptop key"));
                };
                msg.extend_from_slice(&part);
            }
            let sig = obj.get("sig").and_then(|v| v.as_str()).unwrap();
            if !verify_p256_der(&key, &msg, sig) {
                return Err(format!("blob for {p} not signed by the enrolled laptop key"));
            }
        }

        let have: Map<String, Value> = read_json(&self.blobs_file()).unwrap_or_default();
        let n = have.len();
        let replace = js_truthy(body.get("replace"));
        let force = body.get("force") == Some(&Value::Bool(true));

        if replace && n >= 10 && blobs.len() * 2 < n && !force {
            return Err(format!(
                "replace would drop {} of {n} entries (force to do it)",
                n - blobs.len()
            ));
        }

        let mut merged = if replace { Map::new() } else { have };
        for (k, v) in blobs {
            merged.insert(k.clone(), v.clone());
        }

        fs::create_dir_all(self.paths.vault()).map_err(|e| e.to_string())?;
        write_json(&self.blobs_file(), &merged).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn blob(&self, path: &str) -> Option<Value> {
        let map: Map<String, Value> = read_json(&self.blobs_file())?;
        map.get(path).cloned()
    }

    // ------------------------------------------------------------------ grants phrasing

    /// The host whose login entry (`T.unlock`) matches `entry`, if any.
    pub fn unlock_host(&self, entry: &str) -> Option<String> {
        let doc = self.trust_doc()?;
        let unlock = doc.get("unlock")?.as_object()?;
        unlock
            .iter()
            .find(|(_, v)| v.as_str() == Some(entry))
            .map(|(k, _)| k.clone())
    }

    /// The decoded header of `entry`'s phone blob (`h`: attrs, exported, expires).
    fn blob_header(&self, entry: &str) -> Option<Value> {
        let h = decode_b64(self.blob(entry)?.get("h")?.as_str()?)?;
        serde_json::from_slice(&h).ok()
    }

    fn has_totp(&self, entry: &str) -> bool {
        self.blob_header(entry)
            .and_then(|h| h.get("attrs").and_then(|v| v.as_array()).cloned())
            .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some("totp")))
    }

    /// Can the phone answer this request? A test request or a laptop-signed one-shot `broker`
    /// request carries its own sealed blob; any other needs a vault blob for its entry that has
    /// not expired. Without one the phone refuses it ("not on the phone yet"): only the laptop's
    /// dialog can answer it, and it reseals the phone's blobs then.
    pub fn on_phone(&self, req: &Map<String, Value>) -> bool {
        req.get("test") == Some(&Value::Bool(true))
            || (req.get("kind").and_then(Value::as_str) == Some("broker")
                && req.get("blob").is_some_and(Value::is_object))
            || self
                .blob_header(&js_string_or(req.get("entry"), ""))
                .and_then(|h| h.get("expires").and_then(Value::as_u64))
                .is_some_and(|exp| exp > now_ms())
    }

    /// Card text after the requester's name, matching `web/approvals.ts` & the phone/laptop dialogs.
    pub fn grants(&self, req: &Map<String, Value>) -> String {
        let entry = js_string_or(req.get("entry"), "?");
        let lease_ms = req
            .get("lease_ms")
            .and_then(|v| {
                if let Some(n) = v.as_f64() {
                    Some(n)
                } else if let Some(s) = v.as_str() {
                    s.trim().parse::<f64>().ok()
                } else {
                    None
                }
            })
            .filter(|n| n.is_finite() && *n != 0.0)
            .unwrap_or(12.0 * 3_600_000.0);
        let hours = (lease_ms / 3_600_000.0).round() as i64;

        let kind = req.get("kind").and_then(|v| v.as_str());
        if kind == Some("desktop-unlock") {
            let host = js_string_or(req.get("host"), "the laptop");
            return format!("wants to unlock {host} (screen + keyring)");
        }
        if kind == Some("broker") {
            return format!("requests one-shot {entry}");
        }
        if kind != Some("lease") {
            return format!("wants {entry}");
        }
        if let Some(h) = self.unlock_host(&entry) {
            return format!("will sudo, reboot and unlock {h} until done (max {hours} h)");
        }
        let totp = if self.has_totp(&entry) {
            " incl. 2FA codes"
        } else {
            ""
        };
        format!("may use {entry}{totp} until done (max {hours} h)")
    }

    // ------------------------------------------------------------------ active leases & revokes

    fn with_revoked<R>(&self, f: impl FnOnce(&mut HashMap<String, u64>) -> R) -> R {
        let mut guard = self.revoked.lock().unwrap();
        let map = guard.get_or_insert_with(|| {
            read_json::<HashMap<String, u64>>(&self.paths.leases_revoked()).unwrap_or_default()
        });
        f(map)
    }

    fn save_revoked(&self, map: &HashMap<String, u64>) {
        let _ = write_json(&self.paths.leases_revoked(), map);
    }

    pub fn set_leases(&self, body: &Value) -> Result<SetLeasesResult, String> {
        self.set_leases_at(body, now_ms())
    }

    pub fn set_leases_at(&self, body: &Value, now: u64) -> Result<SetLeasesResult, String> {
        let host = js_string_or(body.get("host"), "");
        let list = body
            .get("leases")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "host and leases[]".to_string())?;
        if !host_re().is_match(&host) || list.len() > 200 {
            return Err("host and leases[]".to_string());
        }

        let mut clean = Vec::with_capacity(list.len());
        for item in list {
            let Some(obj) = item.as_object() else {
                return Err("each lease: {id, entry, expires, worker?}".to_string());
            };
            let id = js_string_or(obj.get("id"), "");
            let Some(entry) = obj.get("entry").and_then(|v| v.as_str()) else {
                return Err("each lease: {id, entry, expires, worker?}".to_string());
            };
            let Some(expires_f) = obj.get("expires").and_then(|v| v.as_f64()) else {
                return Err("each lease: {id, entry, expires, worker?}".to_string());
            };
            if !is_valid_id(&id) || entry.len() > 300 || !expires_f.is_finite() || expires_f < 0.0 {
                return Err("each lease: {id, entry, expires, worker?}".to_string());
            }
            let worker = truncate_chars(&js_string_or(obj.get("worker"), ""), 40);
            let only = if obj.get("only").and_then(|v| v.as_str()) == Some("desktop-unlock") {
                Some("desktop-unlock".to_string())
            } else {
                None
            };
            let on: Vec<String> = obj
                .get("on")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|h| js_string_or(Some(h), ""))
                        .filter(|h| host_re().is_match(h))
                        .take(8)
                        .collect()
                })
                .unwrap_or_default();
            clean.push(Lease {
                id,
                host: host.clone(),
                entry: entry.to_string(),
                expires: expires_f as u64,
                worker: Some(worker),
                only,
                on: Some(on),
                revoking: None,
                stale: None,
            });
        }

        let changed = {
            let mut map = self.leases.lock().unwrap();
            let prev = map.get(&host).map(|h| h.list.as_slice()).unwrap_or(&[]);
            let changed = prev != clean.as_slice();
            map.insert(
                host,
                HostLeases {
                    at: now,
                    list: clean.clone(),
                },
            );
            changed
        };

        let revoke = self.with_revoked(|rev| {
            let old_len = rev.len();
            rev.retain(|_, until| *until >= now);
            if rev.len() != old_len {
                self.save_revoked(rev);
            }
            clean
                .iter()
                .filter(|l| rev.contains_key(&l.id))
                .map(|l| l.id.clone())
                .collect()
        });

        Ok(SetLeasesResult { revoke, changed })
    }

    pub fn active_leases(&self) -> Vec<Lease> {
        self.active_leases_at(now_ms())
    }

    pub fn active_leases_at(&self, now: u64) -> Vec<Lease> {
        let leases_snapshot: Vec<HostLeases> =
            self.leases.lock().unwrap().values().cloned().collect();
        let mut out = Vec::new();
        self.with_revoked(|rev| {
            for h in &leases_snapshot {
                let stale = now.saturating_sub(h.at) >= LEASE_STALE_MS;
                for l in &h.list {
                    if l.expires <= now {
                        continue;
                    }
                    let mut entry = l.clone();
                    if rev.contains_key(&entry.id) {
                        entry.revoking = Some(true);
                    }
                    if stale {
                        entry.stale = Some(true);
                    }
                    out.push(entry);
                }
            }
        });
        out.sort_by_key(|l| l.expires);
        out
    }

    pub fn revoke_lease(&self, id: &str) -> Result<(), String> {
        let found = {
            let map = self.leases.lock().unwrap();
            map.values()
                .flat_map(|h| h.list.iter())
                .find(|l| l.id == id)
                .cloned()
        };
        let Some(lease) = found else {
            return Err("no such lease".to_string());
        };
        self.with_revoked(|rev| {
            rev.insert(id.to_string(), lease.expires);
            self.save_revoked(rev);
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as B64;
    use ecdsa::signature::Signer as _;
    use p256::ecdsa::SigningKey;
    use p256::pkcs8::EncodePublicKey as _;
    use std::time::Instant;
    use tempfile::tempdir;

    fn b64_json(v: &Value) -> String {
        B64.encode(serde_json::to_vec(v).unwrap())
    }

    fn gen_key() -> SigningKey {
        loop {
            let mut b = [0u8; 32];
            perch_core::fs_util::fill_random(&mut b);
            if let Ok(k) = SigningKey::from_slice(&b) {
                return k;
            }
        }
    }

    fn spki_b64(k: &SigningKey) -> String {
        B64.encode(p256::PublicKey::from(k.verifying_key()).to_public_key_der().unwrap().as_bytes())
    }

    fn sign_der_b64(k: &SigningKey, msg: &[u8]) -> String {
        let sig: DerSignature = k.sign(msg);
        B64.encode(sig.as_bytes())
    }

    fn trust_doc_bytes(k: &SigningKey, unlock: Option<Value>) -> Vec<u8> {
        let mut obj = json!({
            "v": 1,
            "phone": "49DF",
            "laptop": spki_b64(k),
            "daemons": {}
        });
        if let Some(u) = unlock {
            obj["unlock"] = u;
        }
        serde_json::to_vec(&obj).unwrap()
    }

    fn mk_blob(k: &SigningKey, h_b64: &str, ct_b64: &str) -> Value {
        let nonce = "bg==";
        let wk = "dw==";
        let mut msg = Vec::new();
        for part in [h_b64, nonce, ct_b64, wk] {
            msg.extend_from_slice(&B64.decode(part).unwrap());
        }
        json!({
            "h": h_b64,
            "nonce": nonce,
            "ct": ct_b64,
            "wk": wk,
            "sig": sign_der_b64(k, &msg),
        })
    }

    fn new_store_with_events() -> (tempfile::TempDir, Arc<ApprovalStore>, Arc<Mutex<Vec<NotifySpec>>>) {
        let tmp = tempdir().unwrap();
        let events = Arc::new(Mutex::new(Vec::<NotifySpec>::new()));
        let ev_clone = events.clone();
        let store = Arc::new(ApprovalStore::with_notify(
            Paths::new(tmp.path()),
            Arc::new(move |spec| {
                ev_clone.lock().unwrap().push(spec);
            }),
        ));
        (tmp, store, events)
    }

    #[tokio::test]
    async fn queue_list_notified_long_poll_answer_and_withdraw() {
        let (_tmp, store, events) = new_store_with_events();

        let r1 = json!({
            "v": 1,
            "id": "req-0001-aaaa",
            "entry": "test/perch-approval-test",
            "purpose": "e2e",
            "worker": "w1",
            "host": "gs"
        });
        let a1 = store
            .queue(&json!({ "b": b64_json(&r1), "sig": "c2ln" }))
            .expect("queued");
        assert_eq!(a1.state, ApprovalState::Open);
        assert_eq!(a1.expires - a1.created, 4 * 3_600_000);
        assert!(events.lock().unwrap().iter().any(|e| {
            e.kind == NotifyKind::Approval
                && e.tag == "a:req-0001-aaaa"
                && e.title == "w1 wants test/perch-approval-test"
        }));

        // Idempotent re-queue with identical bytes
        let a1_again = store
            .queue(&json!({ "b": b64_json(&r1), "sig": "c2ln" }))
            .expect("idempotent");
        assert_eq!(a1_again.id, a1.id);

        // Same id with different bytes refused
        let mut r1_diff = r1.clone();
        r1_diff["entry"] = json!("x");
        assert_eq!(
            store.queue(&json!({ "b": b64_json(&r1_diff), "sig": "c2ln" })),
            Err("id already used".to_string())
        );

        // Bad id and non-base64 refused
        assert!(store
            .queue(&json!({ "b": b64_json(&json!({"id": "bad id!"})), "sig": "" }))
            .is_err());
        assert!(store.queue(&json!({ "b": "%%%", "sig": "" })).is_err());
        assert_eq!(store.list_approvals(false).len(), 1);

        // Phone notified receipt (and last-5 cap)
        for i in 0..7 {
            let n = store
                .notified("req-0001-aaaa", &json!({ "by": format!("phone{i}"), "shown": true }))
                .unwrap();
            assert!(n.notified.as_ref().unwrap().len() <= 5);
        }
        let fetched = store.get_approval("req-0001-aaaa", 0.0).await.unwrap();
        let notifs = fetched.notified.unwrap();
        assert_eq!(notifs.len(), 5);
        assert_eq!(notifs[0].by, "phone2");
        assert_eq!(notifs[4].by, "phone6");
        assert_eq!(
            store.notified("req-nope-0000", &json!({})),
            Err("no such request".to_string())
        );

        // Long-poll wakes immediately on answer
        let store_bg = store.clone();
        let t0 = Instant::now();
        let waiter = tokio::spawn(async move { store_bg.get_approval("req-0001-aaaa", 5.0).await });
        tokio::time::sleep(Duration::from_millis(25)).await;
        let ans = store
            .answer(
                "req-0001-aaaa",
                &json!({
                    "a": b64_json(&json!({"id": "req-0001-aaaa", "decision": "approve"})),
                    "sig": "c2ln",
                    "by": "phone"
                }),
            )
            .unwrap();
        let woke = waiter.await.unwrap().unwrap();
        assert_eq!(ans.state, ApprovalState::Approved);
        assert_eq!(ans.answer.as_ref().unwrap().by, "phone");
        assert_eq!(woke.state, ApprovalState::Approved);
        assert!(t0.elapsed() < Duration::from_secs(1));

        // Second answer refused (first wins)
        assert_eq!(
            store.answer(
                "req-0001-aaaa",
                &json!({
                    "a": b64_json(&json!({"decision": "deny"})),
                    "sig": "c2ln",
                    "by": "laptop"
                }),
            ),
            Err("request is approved".to_string())
        );
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.kind == NotifyKind::Closed && e.tag == "a:req-0001-aaaa"));
        assert!(store.list_approvals(false).is_empty());
    }

    #[tokio::test]
    async fn check_approvals_worker_done_expiry_withdraw_and_24h_prune() {
        let (tmp, store, _events) = new_store_with_events();

        store
            .queue(&json!({ "b": b64_json(&json!({"id": "req-0002-bbbb", "worker": "w2"})), "sig": "" }))
            .unwrap();
        store
            .queue(&json!({ "b": b64_json(&json!({"id": "req-0003-cccc"})), "sig": "", "ttl": 1 }))
            .unwrap();
        store
            .queue(&json!({ "b": b64_json(&json!({"id": "req-0004-dddd"})), "sig": "" }))
            .unwrap();

        // Write worker w2 status as done
        fs::create_dir_all(tmp.path().join("agents/w2")).unwrap();
        write_json(
            &tmp.path().join("agents/w2/status.json"),
            &json!({
                "name": "w2",
                "role": "worker",
                "state": "done",
                "pid": 1,
                "started": 1
            }),
        )
        .unwrap();

        // Force req-0003-cccc past expiry
        let p3 = tmp.path().join("approvals/req-0003-cccc.json");
        let mut exp: Approval = read_json(&p3).unwrap();
        exp.expires = now_ms().saturating_sub(1);
        write_json(&p3, &exp).unwrap();

        store.check_approvals();
        let st: HashMap<String, ApprovalState> = store
            .list_approvals(true)
            .into_iter()
            .map(|a| (a.id, a.state))
            .collect();
        assert_eq!(st.get("req-0002-bbbb"), Some(&ApprovalState::Withdrawn));
        assert_eq!(st.get("req-0003-cccc"), Some(&ApprovalState::Expired));
        assert_eq!(st.get("req-0004-dddd"), Some(&ApprovalState::Open));

        let w = store.withdraw("req-0004-dddd").unwrap();
        assert_eq!(w.state, ApprovalState::Withdrawn);

        // Long-poll on ended request returns at once
        let t1 = Instant::now();
        let got = store.get_approval("req-0004-dddd", 5.0).await.unwrap();
        assert_eq!(got.state, ApprovalState::Withdrawn);
        assert!(t1.elapsed() < Duration::from_millis(100));

        // 24h prune drops old ended approvals
        let future = now_ms() + KEEP_ENDED_MS + 1000;
        store.check_approvals_at(future);
        assert!(store.list_approvals(true).is_empty());
    }

    #[test]
    fn phone_keys_trust_ecdsa_p256_and_blobs_shrink_guard() {
        let (_tmp, store, _events) = new_store_with_events();

        // Phone keys
        assert!(store.phone_keys().is_none());
        assert!(store.set_phone_keys(&json!({ "vault": "" })).is_err());
        store
            .set_phone_keys(&json!({
                "vault": "dmF1bHQ=",
                "answer": "YW5z",
                "vaultChain": ["Y2VydA=="],
                "strongbox": true,
                "challenge": "Y2g="
            }))
            .unwrap();
        let pk = store.phone_keys().unwrap();
        assert_eq!(pk["strongbox"], json!(true));
        assert_eq!(pk["mgf1"], json!("sha1"));
        assert_eq!(pk["challenge"], json!("Y2g="));

        // Trust & blobs with P-256 ECDSA
        assert!(store.trust().is_none());
        assert!(store.set_trust(&json!({ "t": "" })).is_err());

        let laptop = gen_key();
        let other = gen_key();
        let doc_laptop = trust_doc_bytes(&laptop, None);
        let doc_other = trust_doc_bytes(&other, None);

        assert!(store.set_blobs(&json!({ "blobs": {} })).is_err());
        // Trust signed by wrong key refused
        assert!(store
            .set_trust(&json!({
                "t": B64.encode(&doc_laptop),
                "sig": sign_der_b64(&other, &doc_laptop)
            }))
            .is_err());
        // Valid trust stored
        store
            .set_trust(&json!({
                "t": B64.encode(&doc_laptop),
                "sig": sign_der_b64(&laptop, &doc_laptop)
            }))
            .unwrap();
        assert!(store.trust().is_some());
        // New laptop key refused without force
        assert!(store
            .set_trust(&json!({
                "t": B64.encode(&doc_other),
                "sig": sign_der_b64(&other, &doc_other)
            }))
            .is_err());
        // Same laptop key accepted again
        store
            .set_trust(&json!({
                "t": B64.encode(&doc_laptop),
                "sig": sign_der_b64(&laptop, &doc_laptop)
            }))
            .unwrap();
        // New laptop key accepted with force: true, then switch back with force: true
        store
            .set_trust(&json!({
                "t": B64.encode(&doc_other),
                "sig": sign_der_b64(&other, &doc_other),
                "force": true
            }))
            .unwrap();
        store
            .set_trust(&json!({
                "t": B64.encode(&doc_laptop),
                "sig": sign_der_b64(&laptop, &doc_laptop),
                "force": true
            }))
            .unwrap();

        let bl = mk_blob(&laptop, "aA==", "Yw==");
        // Incomplete, wrong key, tampered refused
        assert!(store
            .set_blobs(&json!({ "blobs": { "a/b": { "h": "aA==" } } }))
            .is_err());
        assert!(store
            .set_blobs(&json!({ "blobs": { "a/b": mk_blob(&other, "aA==", "Yw==") } }))
            .is_err());
        let mut tampered = bl.clone();
        tampered["ct"] = json!("Yg==");
        assert!(store
            .set_blobs(&json!({ "blobs": { "a/b": tampered } }))
            .is_err());

        // Store, merge, replace small set
        store
            .set_blobs(&json!({ "blobs": { "a/b": bl, "c/d": bl } }))
            .unwrap();
        assert_eq!(store.blob("a/b").unwrap()["ct"], json!("Yw=="));
        store
            .set_blobs(&json!({ "blobs": { "e/f": bl } }))
            .unwrap();
        assert!(store.blob("a/b").is_some() && store.blob("e/f").is_some());
        store
            .set_blobs(&json!({ "blobs": { "e/f": bl }, "replace": true }))
            .unwrap();
        assert!(store.blob("a/b").is_none() && store.blob("e/f").is_some());

        // Catastrophic shrink guard: 20 -> 2 refused without force, succeeds with force
        let mut many = Map::new();
        for i in 0..20 {
            many.insert(format!("m/{i}"), bl.clone());
        }
        store
            .set_blobs(&json!({ "blobs": Value::Object(many), "replace": true }))
            .unwrap();
        assert!(store
            .set_blobs(&json!({ "blobs": { "m/1": bl, "m/2": bl }, "replace": true }))
            .is_err());
        assert!(store.blob("m/19").is_some());
        store
            .set_blobs(&json!({ "blobs": { "m/1": bl, "m/2": bl }, "replace": true, "force": true }))
            .unwrap();
        assert!(store.blob("m/19").is_none());
    }

    #[test]
    fn grants_and_leases_lifecycle_restart_stale_and_cross_host_immunity() {
        let (tmp, store, events) = new_store_with_events();

        let laptop = gen_key();
        let tdoc = trust_doc_bytes(&laptop, Some(json!({ "laptop": "Ops/laptop" })));
        store
            .set_trust(&json!({
                "t": B64.encode(&tdoc),
                "sig": sign_der_b64(&laptop, &tdoc)
            }))
            .unwrap();

        let h_totp = b64_json(&json!({ "attrs": ["password", "totp"] }));
        let h_pw = b64_json(&json!({ "attrs": ["password"] }));
        store
            .set_blobs(&json!({
                "blobs": {
                    "Ops/Cloud": mk_blob(&laptop, &h_totp, "Yw=="),
                    "Ops/laptop": mk_blob(&laptop, &h_pw, "Yw=="),
                }
            }))
            .unwrap();

        // grants() phrasing
        let as_map = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            store.grants(&as_map(json!({
                "kind": "desktop-unlock",
                "host": "laptop"
            }))),
            "wants to unlock laptop (screen + keyring)"
        );
        assert_eq!(
            store.grants(&as_map(json!({
                "kind": "lease",
                "entry": "Ops/laptop",
                "lease_ms": 12 * 3_600_000
            }))),
            "will sudo, reboot and unlock laptop until done (max 12 h)"
        );
        assert_eq!(
            store.grants(&as_map(json!({
                "kind": "lease",
                "entry": "Ops/Cloud"
            }))),
            "may use Ops/Cloud incl. 2FA codes until done (max 12 h)"
        );
        assert_eq!(
            store.grants(&as_map(json!({
                "kind": "lease",
                "entry": "a/b"
            }))),
            "may use a/b until done (max 12 h)"
        );

        let q = store
            .queue(&json!({
                "b": b64_json(&json!({
                    "v": 1,
                    "kind": "lease",
                    "id": "kp-lease-0001",
                    "entry": "Ops/Cloud",
                    "worker": "w3",
                    "host": "ws"
                })),
                "sig": "c2ln"
            }))
            .unwrap();
        assert_eq!(q.id, "kp-lease-0001");
        assert!(events.lock().unwrap().iter().any(|e| {
            e.tag == "a:kp-lease-0001"
                && e.title == "w3 may use Ops/Cloud incl. 2FA codes until done (max 12 h)"
        }));

        // Leases
        let now = now_ms();
        let mk_lease = |id: &str, mins: u64| {
            json!({
                "id": id,
                "entry": "Ops/Cloud",
                "worker": "w3",
                "expires": now + mins * 60_000,
                "value": "must-not-be-kept"
            })
        };
        let p1 = store
            .set_leases_at(
                &json!({
                    "host": "workstation",
                    "leases": [mk_lease("kp-aaaa0001", 600), mk_lease("kp-aaaa0002", 30)]
                }),
                now,
            )
            .unwrap();
        assert!(p1.changed);
        assert!(p1.revoke.is_empty());

        let active = store.active_leases_at(now);
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].id, "kp-aaaa0002"); // sorted soonest first
        assert!(!serde_json::to_string(&active[0]).unwrap().contains("must-not-be-kept"));

        // Bad posts refused
        assert!(store
            .set_leases(&json!({ "host": "bad host!", "leases": [] }))
            .is_err());
        assert!(store
            .set_leases(&json!({ "host": "x", "leases": [{ "id": "no" }] }))
            .is_err());

        // Revoke
        store.revoke_lease("kp-aaaa0001").unwrap();
        let active_rev = store.active_leases_at(now);
        assert_eq!(
            active_rev.iter().find(|l| l.id == "kp-aaaa0001").unwrap().revoking,
            Some(true)
        );
        assert_eq!(
            store.revoke_lease("kp-nope-0000"),
            Err("no such lease".to_string())
        );

        // Survives restart (fresh ApprovalStore reading leases-revoked.json)
        let restarted = ApprovalStore::new(Paths::new(tmp.path()));
        let r_fresh = restarted
            .set_leases_at(
                &json!({
                    "host": "workstation",
                    "leases": [{ "id": "kp-aaaa0001", "entry": "x", "expires": now + 60_000 }]
                }),
                now,
            )
            .unwrap();
        assert_eq!(r_fresh.revoke, vec!["kp-aaaa0001".to_string()]);

        // Empty post & cross-host post do NOT clear the revoke
        store
            .set_leases_at(&json!({ "host": "workstation", "leases": [] }), now)
            .unwrap();
        store
            .set_leases_at(&json!({ "host": "otherhost", "leases": [] }), now)
            .unwrap();
        let p2 = store
            .set_leases_at(
                &json!({
                    "host": "workstation",
                    "leases": [mk_lease("kp-aaaa0001", 600), mk_lease("kp-aaaa0002", 30)]
                }),
                now,
            )
            .unwrap();
        assert_eq!(p2.revoke, vec!["kp-aaaa0001".to_string()]);

        // Stale after 3 minutes
        let stale_list = store.active_leases_at(now + LEASE_STALE_MS);
        assert_eq!(stale_list[0].stale, Some(true));

        // Dropped by daemon: gone
        let p3 = store
            .set_leases_at(
                &json!({
                    "host": "workstation",
                    "leases": [mk_lease("kp-aaaa0002", 30)]
                }),
                now,
            )
            .unwrap();
        assert!(p3.revoke.is_empty());
        let final_active = store.active_leases_at(now);
        assert_eq!(final_active.len(), 1);
        assert_eq!(final_active[0].revoking, None);
    }

    fn lease_req(id: &str, session: &str, entry: &str) -> Value {
        let worker = session.strip_prefix("perch:").and_then(|s| s.split('@').next()).unwrap_or("");
        json!({ "b": b64_json(&json!({"v": 1, "kind": "lease", "id": id, "host": "workstation",
            "session": session, "worker": worker, "entry": entry, "purpose": "p"})), "sig": "c2ln" })
    }

    #[test]
    fn a_new_request_supersedes_the_same_requesters_older_one() {
        let (_tmp, store, events) = new_store_with_events();
        let s = "perch:w5@workstation";
        store.queue(&lease_req("kp-sup-0001", s, "Ops/Website stage")).unwrap();
        store.queue(&lease_req("kp-sup-0002", s, "Ops/Website admin")).unwrap();
        // Same requester, same entry: the old card closes (a Closed push for the phone too).
        store.queue(&lease_req("kp-sup-0003", s, "Ops/Website stage")).unwrap();
        // Another worker asking for the same entry keeps its own card.
        store.queue(&lease_req("kp-sup-0004", "perch:w6@workstation", "Ops/Website stage")).unwrap();
        // The idempotent re-post of the newest one changes nothing.
        store.queue(&lease_req("kp-sup-0003", s, "Ops/Website stage")).unwrap();
        let st: HashMap<String, ApprovalState> =
            store.list_approvals(true).into_iter().map(|a| (a.id, a.state)).collect();
        assert_eq!(st["kp-sup-0001"], ApprovalState::Withdrawn);
        assert_eq!(st["kp-sup-0002"], ApprovalState::Open);
        assert_eq!(st["kp-sup-0003"], ApprovalState::Open);
        assert_eq!(st["kp-sup-0004"], ApprovalState::Open);
        assert!(events.lock().unwrap().iter().any(|e| e.kind == NotifyKind::Closed && e.tag == "a:kp-sup-0001"));
        assert_eq!(store.pending_summaries().len(), 3);
        // Requests without a session or worker are never matched.
        store.queue(&lease_req("kp-anon-0001", "", "x/y")).unwrap();
        store.queue(&lease_req("kp-anon-0002", "", "x/y")).unwrap();
        assert_eq!(store.list_approvals(false).len(), 5);
    }

    #[test]
    fn requests_without_a_phone_blob_are_laptop_only() {
        let (_tmp, store, events) = new_store_with_events();
        let laptop = gen_key();
        let tdoc = trust_doc_bytes(&laptop, None);
        store.set_trust(&json!({ "t": B64.encode(&tdoc), "sig": sign_der_b64(&laptop, &tdoc) })).unwrap();
        let h = |exp: u64| b64_json(&json!({ "attrs": ["password"], "expires": exp }));
        store
            .set_blobs(&json!({ "blobs": {
                "Ops/Cloudflare API token": mk_blob(&laptop, &h(now_ms() + 86_400_000), "Yw=="),
                "Ops/old": mk_blob(&laptop, &h(now_ms() - 1), "Yw=="),
            } }))
            .unwrap();
        let s = "perch:w7@workstation";
        store.queue(&lease_req("kp-lo-0001", s, "Ops/Cloudflare API token")).unwrap();
        store.queue(&lease_req("kp-lo-0002", s, "Ops/Website stage")).unwrap();
        store.queue(&lease_req("kp-lo-0003", s, "Ops/old")).unwrap();
        store
            .queue(&json!({ "b": b64_json(&json!({"id": "test-lo-0004", "kind": "lease", "entry": "test/x", "test": true})), "sig": "" }))
            .unwrap();
        let lo: HashMap<String, Option<bool>> =
            store.pending_summaries().into_iter().map(|x| (x.id, x.laptop_only)).collect();
        assert_eq!(lo["kp-lo-0001"], None);
        assert_eq!(lo["kp-lo-0002"], Some(true)); // added on a replica after the last seal
        assert_eq!(lo["kp-lo-0003"], Some(true)); // sealed more than 30 days ago
        assert_eq!(lo["test-lo-0004"], None);
        let body = |tag: &str| events.lock().unwrap().iter().find(|e| e.tag == tag).unwrap().body.clone();
        assert_eq!(body("a:kp-lo-0001"), "p");
        assert_eq!(body("a:kp-lo-0002"), format!("{LAPTOP_ONLY_HINT} · p"));
        // Once the laptop reseals, the same request can be answered on the phone.
        store
            .set_blobs(&json!({ "blobs": { "Ops/Website stage": mk_blob(&laptop, &h(now_ms() + 86_400_000), "Yw==") } }))
            .unwrap();
        let x = store.pending_summaries().into_iter().find(|x| x.id == "kp-lo-0002").unwrap();
        assert_eq!(x.laptop_only, None);
    }

    #[test]
    fn broker_kind_is_on_phone_and_preserves_kind_and_grants() {
        let (_tmp, store, events) = new_store_with_events();
        let body = json!({
            "b": b64_json(&json!({
                "id": "brk-0000111122223333",
                "kind": "broker",
                "host": "laptop",
                "broker": "messenger",
                "entry": "Messenger: Send once",
                "purpose": "Recipient: Note to Self (Alice)\nExact message:\ntest",
                "digest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "blob": { "h": "e30=", "nonce": "AA==", "ct": "AA==", "wk": "AA==", "sig": "AA==" },
            })),
            "sig": "AA==",
        });
        store.queue(&body).unwrap();
        let list = store.pending_summaries();
        let x = list.iter().find(|x| x.id == "brk-0000111122223333").unwrap();
        assert_eq!(x.kind.as_deref(), Some("broker"));
        assert_eq!(x.laptop_only, None);
        assert_eq!(x.grants, "requests one-shot Messenger: Send once");
        let ev = events
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.tag == "a:brk-0000111122223333")
            .unwrap()
            .clone();
        assert!(!ev.body.contains(LAPTOP_ONLY_HINT));
    }
}

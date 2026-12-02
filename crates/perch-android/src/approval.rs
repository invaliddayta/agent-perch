//! One approval request as decoded from its own signed bytes (`ApprovalsActivity.Req`), the
//! phone's checks before the fingerprint prompt (`Approve.start`), and every text the screens,
//! the system prompt and the result toast show.

use crate::trust::{self, TrustDoc};
use crate::util::{get_str, opt_bool, opt_long, opt_str, unb64};
use serde_json::{Value, json};

/// The longest lease a request may ask for (12 hours).
pub const MAX_LEASE: i64 = 12 * 3_600_000;

#[derive(Debug, Clone)]
pub struct Req {
    pub id: String,
    pub sig: String,
    pub state: String,
    pub b: Vec<u8>,
    pub r: Value,
    pub created: i64,
    pub expires: i64,
}

impl Req {
    /// `Req.of`: everything from the request bytes; the relay's copy only for state and a
    /// shorter expiry.
    pub fn of(ap: &Value) -> Result<Req, String> {
        let id = get_str(ap, "id")?;
        let b = unb64(&get_str(ap, "b")?)?;
        let r: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
        if !r.is_object() {
            return Err("request bytes are not a JSON object".into());
        }
        if id != opt_str(&r, "id", "") {
            return Err("id mismatch".into());
        }
        let created = opt_long(&r, "created", opt_long(ap, "created", 0));
        let e = opt_long(&r, "expires", i64::MAX);
        let expires = e.min(opt_long(ap, "expires", e));
        Ok(Req {
            id,
            sig: opt_str(ap, "sig", ""),
            state: opt_str(ap, "state", "open"),
            b,
            r,
            created,
            expires,
        })
    }

    pub fn who(&self) -> String {
        let w = opt_str(&self.r, "worker", "");
        if w.is_empty() {
            opt_str(&self.r, "host", "an agent")
        } else {
            w
        }
    }

    /// A desktop-unlock request: the laptop daemon unlocks screen and keyring with the value.
    pub fn unlock(&self) -> bool {
        opt_str(&self.r, "kind", "") == "desktop-unlock"
    }

    /// A one-shot personal broker action request (Signal/WhatsApp/Instagram/ADB), carrying a
    /// laptop-signed StrongBox challenge blob.
    pub fn broker(&self) -> bool {
        opt_str(&self.r, "kind", "") == "broker"
    }

    pub fn test(&self) -> bool {
        opt_bool(&self.r, "test")
    }

    pub fn host(&self) -> String {
        opt_str(&self.r, "host", "")
    }

    pub fn entry(&self) -> String {
        if self.unlock() {
            "Unlock laptop".into()
        } else {
            opt_str(&self.r, "entry", "?")
        }
    }

    /// What approving a lease grants (LEASE.md). The login entry a host's trust document names:
    /// sudo, reboot and unlock it.
    pub fn grants(&self, totp: bool, trust: Option<&TrustDoc>) -> String {
        let ms = opt_long(&self.r, "lease_ms", MAX_LEASE);
        // Math.round(ms / 3600_000.0)
        let h = ((ms as f64 / 3_600_000.0) + 0.5).floor().max(1.0) as i64;
        let entry = opt_str(&self.r, "entry", "");
        let host = trust.and_then(|t| {
            t.unlock
                .iter()
                .find_map(|(host, e)| (e.as_str() == Some(entry.as_str())).then(|| host.clone()))
        });
        match host {
            Some(host) => format!(
                "{} will sudo, reboot and unlock {host} until done (max {h} h)",
                self.who()
            ),
            None => format!(
                "{} may use {}{} until done (max {h} h)",
                self.who(),
                self.entry(),
                if totp { " incl. 2FA codes" } else { "" }
            ),
        }
    }

    /// The label of the "Deny?" confirmation.
    pub fn deny_label(&self) -> String {
        format!("{} wants {}", self.who(), self.entry())
    }
}

/// Which blob an approvable request opens, and how it gets checked.
#[derive(Debug, PartialEq)]
pub enum BlobSource {
    /// A test request carries its own dummy blob.
    Test(Value),
    /// A one-shot laptop broker request carries a laptop-signed challenge blob.
    Broker {
        blob: Value,
        id: String,
        digest: String,
    },
    /// Fetch `api/vault/blob?path=entry` and check it (attr: what a desktop unlock needs).
    Fetch {
        entry: String,
        attr: Option<&'static str>,
    },
}

/// `Approve.start` up to the blob: the phone's own checks; the relay's state is not trusted.
pub fn precheck(
    q: &Req,
    trust: Option<&TrustDoc>,
    now: i64,
    answered: bool,
) -> Result<BlobSource, String> {
    if q.state != "open" {
        return Err(format!("this request is already {}", q.state));
    }
    if now > opt_long(&q.r, "expires", 0) {
        return Err("this request has expired".into());
    }
    if answered {
        return Err("this request was already answered here (replayed)".into());
    }
    if q.broker() {
        if q.test() {
            return Err("a broker request may not be a test".into());
        }
        trust::check_request(trust, &q.r, &q.b, &q.sig)?;
        let digest = opt_str(&q.r, "digest", "");
        if digest.is_empty() {
            return Err("broker request missing digest".into());
        }
        let bl = match q.r.get("blob") {
            Some(v @ Value::Object(_)) => v.clone(),
            _ => return Err("broker request missing challenge blob".into()),
        };
        return Ok(BlobSource::Broker {
            blob: bl,
            id: q.id.clone(),
            digest,
        });
    } else if q.unlock() {
        // Only the login entry the laptop's trust document names for that host, never a test.
        let named = trust.and_then(|t| {
            t.unlock.get(&q.host()).map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
        });
        if q.test()
            || trust.is_none()
            || named.as_deref() != Some(opt_str(&q.r, "entry", "").as_str())
        {
            return Err("a desktop unlock may only use the login entry the laptop named".into());
        }
    } else if opt_str(&q.r, "kind", "") != "lease" {
        return Err("unknown kind of request".into());
    } else {
        let ms = opt_long(&q.r, "lease_ms", 0);
        if ms <= 0 || ms > MAX_LEASE {
            return Err("a lease may last at most 12 h".into());
        }
    }
    if q.test() {
        return test_blob(q).map(BlobSource::Test);
    }
    trust::check_request(trust, &q.r, &q.b, &q.sig)?;
    Ok(BlobSource::Fetch {
        entry: opt_str(&q.r, "entry", ""),
        attr: q.unlock().then_some("password"),
    })
}

/// A test request carries its own dummy blob. Its header must say test (it is bound to the
/// ciphertext as AAD), so a real entry's blob copied into a "test" request never opens.
pub fn test_blob(q: &Req) -> Result<Value, String> {
    let bl = match q.r.get("blob") {
        Some(v @ Value::Object(_)) => v.clone(),
        _ => return Err("No value for blob".into()),
    };
    let h: Value =
        serde_json::from_slice(&unb64(&get_str(&bl, "h")?)?).map_err(|e| e.to_string())?;
    if !opt_bool(&h, "test") {
        return Err("a test request may only carry a test blob".into());
    }
    Ok(bl)
}

/// The texts of the system's fingerprint prompt, straight from the request bytes.
pub fn prompt_texts(q: &Req, blob: &Value, trust: Option<&TrustDoc>) -> Value {
    let purpose = opt_str(&q.r, "purpose", "");
    if q.broker() {
        let br = opt_str(&q.r, "broker", "broker");
        json!({
            "title": q.entry(),
            "subtitle": format!("{br} · {} (one-shot)", q.host()),
            "description": purpose,
        })
    } else if q.unlock() {
        json!({
            "title": "Unlock laptop",
            "subtitle": format!("{} · {} (screen and keyring)", q.who(), q.host()),
            "description": purpose,
        })
    } else {
        let totp = trust::attrs(blob).iter().any(|a| a == "totp");
        json!({
            "title": format!("{}: {}", q.who(), q.entry()),
            "subtitle": q.host(),
            "description": format!("{}\n\n{purpose}", q.grants(totp, trust)),
        })
    }
}

/// The value an approval sends: a desktop unlock only the login password, a lease the whole entry.
pub fn value_of(q: &Req, payload: &Value) -> Result<String, String> {
    if q.unlock() {
        trust::pick(payload, "password")
    } else {
        Ok(payload.to_string())
    }
}

/// The result line after the answer went out.
pub fn sent_message(q: &Req, approved: bool) -> String {
    if !approved {
        format!("Denied: {}", q.entry())
    } else if q.broker() {
        format!(
            "Approved: {} (one-shot, signed for {} only).",
            q.entry(),
            q.host()
        )
    } else if q.unlock() {
        format!(
            "Released: the laptop unlocks itself for {} (the password goes to its daemon only).",
            q.who()
        )
    } else {
        format!(
            "Released {} to {} until done (encrypted for its daemon only).",
            q.entry(),
            q.who()
        )
    }
}

pub fn ago(t: i64, now: i64) -> String {
    let m = ((now - t) / 60_000).max(0);
    if m < 1 {
        "just now".into()
    } else if m < 60 {
        format!("{m} min ago")
    } else {
        format!("{} h {} min ago", m / 60, m % 60)
    }
}

pub fn until(t: i64, now: i64) -> String {
    let m = (t.saturating_sub(now) / 60_000).max(0);
    if m < 60 {
        format!("in {m} min")
    } else {
        format!("in {} h {} min", m / 60, m % 60)
    }
}

/// One card of the approvals screen; `bad` = why it may not be approved.
pub fn card(q: &Req, trust: Option<&TrustDoc>, bad: Option<&str>, now: i64) -> Value {
    let host = q.host();
    let who = q.who();
    let purpose = opt_str(&q.r, "purpose", "");
    let caller = opt_str(&q.r, "caller", "");
    let ok_label = if q.broker() {
        let ok = opt_str(&q.r, "ok", "");
        if ok.is_empty() {
            "Approve".into()
        } else {
            ok
        }
    } else {
        "Approve".into()
    };
    json!({
        "id": q.id,
        "who": who,
        "meta": format!("{}{}", if host.is_empty() || host == who { String::new() } else { format!("{host} · ") }, ago(q.created, now)),
        "entry": q.entry(),
        "wants": if q.broker() {
            format!("One-shot action on {host}")
        } else if q.unlock() {
            format!("screen and keyring of {host}")
        } else {
            q.grants(opt_bool(&q.r, "totp"), trust)
        },
        "purpose": purpose,
        "purposeLabel": if q.broker() { "EXACT ACTION TO APPROVE" } else { "REASON, AS THE AGENT WROTE IT" },
        "caller": caller,
        "expires": format!("expires {}", until(q.expires, now)),
        "test": if q.test() { Value::from("TEST · dummy value") } else { Value::Null },
        "bad": bad.map(|b| format!("Cannot be approved: {b}")),
        "approvable": bad.is_none(),
        "denyLabel": q.deny_label(),
        "deny": "Deny",
        "approve": ok_label,
    })
}

/// The empty approvals screen.
pub fn empty_view() -> Value {
    json!({
        "title": "No pending approvals",
        "sub": "When an agent needs a password, it appears here. Each approval requires your fingerprint and releases only that single entry.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::b64;

    fn req(r: Value, ap_extra: Value) -> Req {
        let mut ap = json!({"id": r["id"], "b": b64(&serde_json::to_vec(&r).unwrap()), "sig": "", "state": "open"});
        for (k, v) in ap_extra.as_object().unwrap() {
            ap[k] = v.clone();
        }
        Req::of(&ap).unwrap()
    }

    #[test]
    fn req_texts() {
        let q = req(
            json!({"id": "kp-1", "kind": "lease", "host": "lap", "worker": "", "entry": "E", "lease_ms": 5_400_000, "created": 0, "expires": 100}),
            json!({"expires": 50}),
        );
        assert_eq!(q.who(), "lap");
        assert_eq!(q.expires, 50);
        assert_eq!(
            q.grants(true, None),
            "lap may use E incl. 2FA codes until done (max 2 h)"
        );
        assert_eq!(q.deny_label(), "lap wants E");
        let t = TrustDoc {
            laptop: vec![],
            daemons: Default::default(),
            unlock: json!({"lap": "E"}).as_object().unwrap().clone(),
            laptop_code: String::new(),
        };
        assert_eq!(
            q.grants(false, Some(&t)),
            "lap will sudo, reboot and unlock lap until done (max 2 h)"
        );
        let u = req(
            json!({"id": "kp-2", "kind": "desktop-unlock", "host": "lap", "worker": "w"}),
            json!({}),
        );
        assert_eq!(
            (u.entry().as_str(), u.who().as_str()),
            ("Unlock laptop", "w")
        );
        assert_eq!(
            sent_message(&u, true),
            "Released: the laptop unlocks itself for w (the password goes to its daemon only)."
        );
        assert_eq!(sent_message(&q, false), "Denied: E");
        assert_eq!(
            sent_message(&q, true),
            "Released E to lap until done (encrypted for its daemon only)."
        );
        let ap = json!({"id": "x", "b": b64(b"{\"id\":\"y\"}")});
        assert_eq!(Req::of(&ap).unwrap_err(), "id mismatch");
    }

    #[test]
    fn clock_texts() {
        assert_eq!(ago(0, 30_000), "just now");
        assert_eq!(ago(0, 5 * 60_000), "5 min ago");
        assert_eq!(ago(0, 125 * 60_000), "2 h 5 min ago");
        assert_eq!(until(10 * 60_000, 0), "in 10 min");
        assert_eq!(until(61 * 60_000, 0), "in 1 h 1 min");
        assert_eq!(until(0, 99), "in 0 min");
    }

    #[test]
    fn broker_request_checks_and_texts() {
        use p256::ecdsa::{Signature, SigningKey, signature::Signer};
        use p256::pkcs8::EncodePublicKey;

        let sk = SigningKey::from_bytes(&[7u8; 32].into()).unwrap();
        let spki = sk.verifying_key().to_public_key_der().unwrap().as_bytes().to_vec();
        let sign = |msg: &[u8]| -> String {
            let s: Signature = sk.sign(msg);
            b64(s.to_der().as_bytes())
        };
        let t = TrustDoc {
            laptop: spki.clone(),
            daemons: json!({"laptop": b64(&spki)}).as_object().unwrap().clone(),
            unlock: Default::default(),
            laptop_code: "AAAA-BBBB-CCCC".into(),
        };
        let mk_blob = |hdr: Value| -> Value {
            let h = serde_json::to_vec(&hdr).unwrap();
            let (nonce, ct, wk) = (b"123456789012".as_slice(), b"ct".as_slice(), b"wk".as_slice());
            let mut msg = h.clone();
            msg.extend_from_slice(nonce);
            msg.extend_from_slice(ct);
            msg.extend_from_slice(wk);
            json!({
                "h": b64(&h),
                "nonce": b64(nonce),
                "ct": b64(ct),
                "wk": b64(wk),
                "sig": sign(&msg),
            })
        };
        let digest = "a".repeat(64);
        let bl = mk_blob(json!({
            "v": 1, "kind": "broker", "phone": "1111-2222-3333",
            "id": "brk-12345678", "digest": digest, "expires": 5000
        }));
        trust::check_broker_blob(&t, &bl, "1111-2222-3333", "brk-12345678", &digest, 1000).unwrap();
        assert!(trust::check_broker_blob(&t, &bl, "1111-2222-3333", "brk-other", &digest, 1000).is_err());
        assert!(trust::check_broker_blob(&t, &bl, "1111-2222-3333", "brk-12345678", "bad", 1000).is_err());
        assert!(trust::check_broker_blob(&t, &bl, "9999-9999-9999", "brk-12345678", &digest, 1000).is_err());
        assert!(trust::check_broker_blob(&t, &bl, "1111-2222-3333", "brk-12345678", &digest, 6000).is_err());
        let non_broker_bl = mk_blob(json!({
            "v": 1, "phone": "1111-2222-3333", "path": "Ops/laptop", "expires": 5000
        }));
        assert!(trust::check_broker_blob(&t, &non_broker_bl, "1111-2222-3333", "brk-12345678", &digest, 1000).is_err());

        let r = json!({
            "v": 1, "id": "brk-12345678", "kind": "broker", "host": "laptop",
            "broker": "messenger", "entry": "Messenger: Send once",
            "purpose": "Recipient: Note to Self (Alice)\nExact message:\ntest",
            "ok": "Send once", "digest": digest, "blob": bl,
            "created": 100, "expires": 5000
        });
        let raw = serde_json::to_vec(&r).unwrap();
        let q = Req::of(&json!({"id": "brk-12345678", "b": b64(&raw), "sig": sign(&raw), "state": "open"})).unwrap();
        assert!(q.broker());
        assert!(matches!(
            precheck(&q, Some(&t), 1000, false).unwrap(),
            BlobSource::Broker { .. }
        ));
        let p = prompt_texts(&q, &bl, Some(&t));
        assert_eq!(p["title"], "Messenger: Send once");
        assert_eq!(p["subtitle"], "messenger · laptop (one-shot)");
        let c = card(&q, Some(&t), None, 1000);
        assert_eq!(c["approve"], "Send once");
        assert_eq!(c["purposeLabel"], "EXACT ACTION TO APPROVE");
        assert_eq!(sent_message(&q, true), "Approved: Messenger: Send once (one-shot, signed for laptop only).");
    }
}

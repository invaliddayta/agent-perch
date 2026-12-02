//! Who may ask, and which blobs are real (DESIGN §3.2, §3.3) — `Trust.java` in Rust.
//!
//! Trust document T = {v, phone: this phone's code, laptop: SPKI, daemons: {host: SPKI}, unlock:
//! {host: entry}, at}, signed (SHA256withECDSA) by the trust authority key. The first T that
//! names this phone's code pins the laptop key; every later T must verify under that pinned key.
//! Requests must be signed by the daemon key T lists for their host; blobs by the laptop key,
//! naming this phone, the requested entry and a future expiry.

use crate::crypto::verify;
use crate::util::{get_str, key_code, opt_long, opt_str, unb64};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct TrustDoc {
    pub laptop: Vec<u8>,
    pub daemons: Map<String, Value>,
    /// host -> the one entry a desktop-unlock request of that host may use (its login password)
    pub unlock: Map<String, Value>,
    pub laptop_code: String,
}

/// What loading T decided.
#[derive(Debug, Clone, PartialEq)]
pub enum Loaded {
    /// This phone is not enrolled yet (404, or T names another phone and nothing is pinned).
    NotEnrolled,
    /// T verified; `pin` is the laptop key to pin now (first time only).
    Doc { doc: TrustDoc, pin: Option<String> },
}

/// `Trust.load` after the fetch: `t` = {t, sig}, `pinned` = the pinned laptop key ("" = none),
/// `phone_code` = this phone's code (needed only before the pin).
pub fn load(t: &Value, pinned: &str, phone_code: Option<&str>) -> Result<Loaded, String> {
    let tb = unb64(&get_str(t, "t")?)?;
    let doc: Value = serde_json::from_slice(&tb).map_err(|e| format!("trust document: {e}"))?;
    if !doc.is_object() {
        return Err("trust document is not a JSON object".into());
    }
    let key = if pinned.is_empty() {
        get_str(&doc, "laptop")?
    } else {
        pinned.to_string()
    };
    if pinned.is_empty() {
        let code = phone_code.ok_or("this phone has no keys yet")?;
        if code != opt_str(&doc, "phone", "") {
            return Ok(Loaded::NotEnrolled); // enrolled for another phone key
        }
    }
    let lk = unb64(&key)?;
    if !verify(&lk, &tb, &get_str(t, "sig")?) {
        return Err("trust document not signed by the pinned laptop key".into());
    }
    if key != get_str(&doc, "laptop")? {
        return Err("trust document names another laptop key".into());
    }
    let daemons = match doc.get("daemons") {
        Some(Value::Object(m)) => m.clone(),
        _ => return Err("JSONObject[\"daemons\"] is not a JSONObject.".into()),
    };
    let unlock = match doc.get("unlock") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    Ok(Loaded::Doc {
        doc: TrustDoc {
            laptop_code: key_code(&lk),
            laptop: lk,
            daemons,
            unlock,
        },
        pin: pinned.is_empty().then_some(key),
    })
}

/// `Trust.checkRequest`: request bytes `b` must carry a valid signature of the daemon T lists for
/// their host.
pub fn check_request(t: Option<&TrustDoc>, r: &Value, b: &[u8], sig: &str) -> Result<(), String> {
    let t = t.ok_or("this phone is not enrolled yet (enroll from your trust authority)")?;
    let host = opt_str(r, "host", "");
    let k = t.daemons.get(&host).map(|v| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let k = match k {
        Some(k) if !k.is_empty() => k,
        _ => return Err(format!("no approval daemon key known for host {host}")),
    };
    let spki = unb64(&k).unwrap_or_default();
    if !verify(&spki, b, sig) {
        return Err(format!("not signed by the approval daemon on {host}"));
    }
    Ok(())
}

/// `Trust.blob` after the fetch: the laptop's signature over h||nonce||ct||wk, then the header:
/// this phone, this entry, not expired, and (desktop unlock) the attribute it needs.
pub fn check_blob(
    t: &TrustDoc,
    bl: &Value,
    phone_code: &str,
    entry: &str,
    attr: Option<&str>,
    now: i64,
) -> Result<(), String> {
    let h = unb64(&get_str(bl, "h")?)?;
    let mut signed = h.clone();
    for k in ["nonce", "ct", "wk"] {
        signed.extend_from_slice(&unb64(&get_str(bl, k)?)?);
    }
    if !verify(&t.laptop, &signed, &get_str(bl, "sig")?) {
        return Err("blob not signed by the laptop".into());
    }
    let hh: Value = serde_json::from_slice(&h).map_err(|e| format!("blob header: {e}"))?;
    if phone_code != opt_str(&hh, "phone", "") {
        return Err("blob sealed for another phone key".into());
    }
    if entry != opt_str(&hh, "path", "") {
        return Err("blob is for another entry".into());
    }
    if now > opt_long(&hh, "expires", 0) {
        return Err("blob expired: sync from your trust authority".into());
    }
    if let Some(a) = attr
        && !attrs(bl).iter().any(|x| x == a)
    {
        return Err(format!("{entry} has no {a}"));
    }
    Ok(())
}

/// Verify a one-shot `broker` challenge blob carried inside a laptop-signed broker request:
/// signed by the pinned laptop key, header `kind == "broker"` (cannot substitute a KeePass entry
/// blob), sealed for this phone, bound to this exact request id and digest, and not expired.
pub fn check_broker_blob(
    t: &TrustDoc,
    bl: &Value,
    phone_code: &str,
    id: &str,
    digest: &str,
    now: i64,
) -> Result<(), String> {
    let h = unb64(&get_str(bl, "h")?)?;
    let mut signed = h.clone();
    for k in ["nonce", "ct", "wk"] {
        signed.extend_from_slice(&unb64(&get_str(bl, k)?)?);
    }
    if !verify(&t.laptop, &signed, &get_str(bl, "sig")?) {
        return Err("broker blob not signed by the laptop".into());
    }
    let hh: Value = serde_json::from_slice(&h).map_err(|e| format!("broker blob header: {e}"))?;
    if opt_str(&hh, "kind", "") != "broker" {
        return Err("blob is not a broker challenge".into());
    }
    if phone_code != opt_str(&hh, "phone", "") {
        return Err("broker blob sealed for another phone key".into());
    }
    if id != opt_str(&hh, "id", "") {
        return Err("broker blob is for another request".into());
    }
    if digest.is_empty() || digest != opt_str(&hh, "digest", "") {
        return Err("broker blob digest mismatch".into());
    }
    if now > opt_long(&hh, "expires", 0) {
        return Err("broker blob expired".into());
    }
    Ok(())
}

/// `Trust.attrs`: the attributes a blob's header lists (password, totp); empty if unreadable.
pub fn attrs(bl: &Value) -> Vec<String> {
    let h = bl
        .get("h")
        .and_then(Value::as_str)
        .and_then(|h| unb64(h).ok());
    let hh: Option<Value> = h.and_then(|h| serde_json::from_slice(&h).ok());
    match hh.as_ref().and_then(|v| v.get("attrs")) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// `Trust.pick`: one attribute of an opened payload (a desktop unlock: the login password).
pub fn pick(payload: &Value, attr: &str) -> Result<String, String> {
    match payload.get(attr) {
        None => Err(format!("the entry has no {attr}")),
        Some(_) => get_str(payload, attr),
    }
}

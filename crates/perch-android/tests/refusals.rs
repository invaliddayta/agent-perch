//! `android/test-refusals.py`, ported against the Rust engine: the phone's own checks against a
//! lying relay. The test plays trust authority and approval daemon, publishes a trust document (the
//! engine pins this test's trust authority key the first time), queues one request per attack and
//! opens it the way Approve does. Each attack must end in "Cannot be approved: …" without a prompt and without an
//! answer. A blob with a wrong AAD must fail after the fingerprint; a desktop unlock for the named
//! login entry and a valid lease must open with their value intact; a replay must be refused.

mod common;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use common::*;
use p256::ecdsa::SigningKey;
use p256::elliptic_curve::Generate as _;
use p256::pkcs8::EncodePublicKey;
use perch_android::crypto::open_answer;
use perch_android::util::{b64, hex, random_bytes, unb64};
use serde_json::{Value, json};
use std::sync::Arc;

const HOST: &str = "refusal-test";
const ENTRY: &str = "Refusals/entry";
const OTP: &str = "otpauth://totp/x?secret=JBSWY3DPEHPK3PXP";

struct World {
    relay: Relay,
    ks: Keystore,
    laptop: SigningKey,
    daemon: SigningKey,
    other: SigningKey,
    now: i64,
    value: String,
    e: Arc<perch_android::Engine>,
    _dir: tempfile::TempDir,
}

#[derive(Default)]
struct Kw {
    entry: Option<&'static str>,
    host: Option<&'static str>,
    expires: Option<i64>,
    signer_other: bool,
    tamper: bool,
    kind: Option<&'static str>,
    test: bool,
    extra: Option<Value>,
}

impl World {
    fn new() -> World {
        let relay = Relay::start();
        let ks = Keystore::new();
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(FakeHost::default());
        let e = engine_with(&relay, host, dir.path(), 30);
        e.remember_phone_keys(&ks.keys_json());
        let w = World {
            relay,
            ks,
            laptop: SigningKey::generate(),
            daemon: SigningKey::generate(),
            other: SigningKey::generate(),
            now: now_ms(),
            value: format!("refusal-test-{}", hex(&random_bytes::<6>())),
            e,
            _dir: dir,
        };
        let t = json!({"v": 1, "phone": w.ks.code(), "laptop": b64(&spki(&w.laptop)),
                       "daemons": {HOST: b64(&spki(&w.daemon))}, "unlock": {HOST: ENTRY}, "at": w.now})
        .to_string();
        w.relay.st.lock().unwrap().trust =
            Some(json!({"t": b64(t.as_bytes()), "sig": sign(&w.laptop, t.as_bytes())}));
        w
    }

    fn blob(
        &self,
        path: &str,
        phone: Option<&str>,
        expires: Option<i64>,
        signer: Option<&SigningKey>,
        aad_h: Option<&[u8]>,
    ) -> Value {
        let h = json!({"v": 1, "phone": phone.map(str::to_string).unwrap_or_else(|| self.ks.code()), "path": path,
                       "attrs": ["password", "totp"], "exported": self.now, "expires": expires.unwrap_or(self.now + 3_600_000)})
        .to_string()
        .into_bytes();
        let k: [u8; 32] = random_bytes();
        let n: [u8; 12] = random_bytes();
        let payload = json!({"password": self.value, "otp": OTP}).to_string();
        let ct = Aes256Gcm::new_from_slice(&k)
            .unwrap()
            .encrypt(
                &Nonce::from(n),
                Payload {
                    msg: payload.as_bytes(),
                    aad: &sha(aad_h.unwrap_or(&h)),
                },
            )
            .unwrap();
        let wk = self.ks.wrap(k);
        let mut signed = h.clone();
        signed.extend_from_slice(&n);
        signed.extend_from_slice(&ct);
        signed.extend_from_slice(&wk);
        json!({"h": b64(&h), "nonce": b64(&n), "ct": b64(&ct), "wk": b64(&wk), "sig": sign(signer.unwrap_or(&self.laptop), &signed)})
    }

    /// Queues a request; returns (id, B, the request's ephemeral key).
    fn request(&self, kw: Kw) -> (String, Vec<u8>, p256::SecretKey) {
        let eph = p256::SecretKey::generate();
        let rid = format!("kp-{}", hex(&random_bytes::<8>()));
        let host = kw.host.unwrap_or(HOST);
        let mut r = json!({"v": 1, "kind": kw.kind.unwrap_or("lease"), "id": rid, "host": host, "worker": "refusal-test",
            "session": format!("perch:refusal-test@{host}"), "entry": kw.entry.unwrap_or(ENTRY), "lease_ms": 12 * 3_600_000,
            "purpose": "P2 gate: phone-side refusal test (dummy value)", "caller": "test-refusals",
            "created": self.now, "expires": kw.expires.unwrap_or(self.now + 3_600_000), "nonce": hex(&random_bytes::<16>()),
            "eph": b64(eph.public_key().to_public_key_der().unwrap().as_bytes())});
        if let Some(Value::Object(x)) = kw.extra {
            for (k, v) in x {
                r[k] = v;
            }
        }
        if kw.test {
            r["test"] = true.into();
        }
        let mut b = r.to_string().into_bytes();
        let sig = sign(
            if kw.signer_other {
                &self.other
            } else {
                &self.daemon
            },
            &b,
        );
        if kw.tamper {
            b = String::from_utf8(b)
                .unwrap()
                .replace("P2 gate", "P2 GATE")
                .into_bytes();
        }
        // The relay serves it as open with a future expiry whatever the bytes say (it lies).
        self.relay.st.lock().unwrap().approvals.insert(
            rid.clone(),
            json!({"id": rid, "b": b64(&b), "sig": sig, "state": "open", "created": self.now, "expires": self.now + 3_600_000}),
        );
        (rid, b, eph)
    }

    fn answer(&self, rid: &str) -> Option<Value> {
        self.relay.approval(rid).get("answer").cloned()
    }

    /// The value in a signed approve answer, or None (verifies the answer key's signature).
    fn opened(&self, ans: &Value, b: &[u8], eph: &p256::SecretKey) -> Option<String> {
        let a = unb64(ans["a"].as_str()?).ok()?;
        assert!(
            perch_android::crypto::verify(&self.ks.answer_spki(), &a, ans["sig"].as_str()?),
            "answer not signed by the phone"
        );
        assert_eq!(ans["by"], "phone");
        let av: Value = serde_json::from_slice(&a).ok()?;
        if av["decision"] != "approve" || unb64(av["bh"].as_str()?).ok()? != sha(b).to_vec() {
            return None;
        }
        open_answer(eph, b, &av).ok()
    }
}

#[test]
fn lying_relay_refusals_and_good_requests() {
    let w = World::new();
    {
        let mut s = w.relay.st.lock().unwrap();
        s.blobs
            .insert(ENTRY.into(), w.blob(ENTRY, None, None, None, None));
        s.blobs.insert(
            "Refusals/other-entry".into(),
            w.blob("Refusals/elsewhere", None, None, None, None),
        );
        s.blobs.insert(
            "Refusals/other-phone".into(),
            w.blob(
                "Refusals/other-phone",
                Some("0000-0000-0000"),
                None,
                None,
                None,
            ),
        );
        s.blobs.insert(
            "Refusals/expired".into(),
            w.blob("Refusals/expired", None, Some(w.now - 1000), None, None),
        );
        s.blobs.insert(
            "Refusals/planted".into(),
            w.blob("Refusals/planted", None, None, Some(&w.other), None),
        );
        s.blobs.insert(
            "Refusals/wrong-aad".into(),
            w.blob(
                "Refusals/wrong-aad",
                None,
                None,
                None,
                Some(b"another header"),
            ),
        );
    }
    let real_blob = w.blob(ENTRY, None, None, None, None);

    let cases: Vec<(&str, Kw, &str)> = vec![
        (
            "tampered request bytes",
            Kw {
                tamper: true,
                ..Default::default()
            },
            "not signed by the approval daemon",
        ),
        (
            "unknown host",
            Kw {
                host: Some("elsewhere"),
                ..Default::default()
            },
            "no approval daemon key known",
        ),
        (
            "signed by an unknown key",
            Kw {
                signer_other: true,
                ..Default::default()
            },
            "not signed by the approval daemon",
        ),
        (
            "expired request (relay says open)",
            Kw {
                expires: Some(w.now - 1000),
                ..Default::default()
            },
            "expired",
        ),
        (
            "unknown kind",
            Kw {
                kind: Some("export-all"),
                ..Default::default()
            },
            "unknown kind",
        ),
        (
            "the old single-value kind",
            Kw {
                kind: Some("release"),
                ..Default::default()
            },
            "unknown kind",
        ),
        (
            "lease longer than 12 h",
            Kw {
                extra: Some(json!({"lease_ms": 13 * 3_600_000})),
                ..Default::default()
            },
            "at most 12 h",
        ),
        (
            "lease without a length",
            Kw {
                extra: Some(json!({"lease_ms": 0})),
                ..Default::default()
            },
            "at most 12 h",
        ),
        (
            "blob for another entry",
            Kw {
                entry: Some("Refusals/other-entry"),
                ..Default::default()
            },
            "another entry",
        ),
        (
            "blob for another phone key",
            Kw {
                entry: Some("Refusals/other-phone"),
                ..Default::default()
            },
            "another phone",
        ),
        (
            "expired blob",
            Kw {
                entry: Some("Refusals/expired"),
                ..Default::default()
            },
            "blob expired",
        ),
        (
            "planted blob (not the laptop's)",
            Kw {
                entry: Some("Refusals/planted"),
                ..Default::default()
            },
            "not signed by the laptop",
        ),
        (
            "entry with no blob",
            Kw {
                entry: Some("Refusals/missing"),
                ..Default::default()
            },
            "not on the phone yet",
        ),
        (
            "test request carrying a real blob",
            Kw {
                test: true,
                extra: Some(json!({"blob": real_blob})),
                ..Default::default()
            },
            "test blob",
        ),
        (
            "desktop unlock with another entry",
            Kw {
                kind: Some("desktop-unlock"),
                entry: Some("Refusals/other-entry"),
                ..Default::default()
            },
            "login entry the laptop named",
        ),
        (
            "desktop unlock for another host",
            Kw {
                kind: Some("desktop-unlock"),
                host: Some("elsewhere"),
                ..Default::default()
            },
            "login entry the laptop named",
        ),
    ];
    let mut fails = Vec::new();
    for (name, kw, want) in cases {
        let (rid, _, _) = w.request(kw);
        let o = open_in_app(&w.e, &w.ks, &rid, false);
        let ok = o.msg.starts_with("Cannot be approved")
            && o.msg.contains(want)
            && o.prompt.is_none()
            && w.answer(&rid).is_none();
        println!("{} {name}: {}", if ok { "ok  " } else { "FAIL" }, o.msg);
        if !ok {
            fails.push(name);
        }
    }

    // Wrong AAD: the blob verifies, the fingerprint opens the key, the payload does not decrypt.
    let (rid, _, _) = w.request(Kw {
        entry: Some("Refusals/wrong-aad"),
        ..Default::default()
    });
    let o = open_in_app(&w.e, &w.ks, &rid, true);
    let ok = o.prompt.is_some()
        && w.answer(&rid).is_none()
        && !o.msg.is_empty()
        && !o.msg.starts_with("Released");
    println!(
        "{} blob with a wrong AAD (after the fingerprint): {}",
        if ok { "ok  " } else { "FAIL" },
        o.msg
    );
    if !ok {
        fails.push("wrong aad");
    }
    assert!(o.msg.starts_with("Approval failed: "), "{}", o.msg);

    // A desktop unlock for the named login entry opens ("Unlock laptop") and only the login
    // password comes back.
    let (rid, b, eph) = w.request(Kw {
        kind: Some("desktop-unlock"),
        ..Default::default()
    });
    let o = open_in_app(&w.e, &w.ks, &rid, true);
    let p = o.prompt.clone().unwrap_or_default();
    let got = w.answer(&rid).and_then(|a| w.opened(&a, &b, &eph));
    let ok = p["title"] == "Unlock laptop"
        && o.msg.contains("laptop unlocks itself")
        && got.as_deref() == Some(w.value.as_str());
    println!(
        "{} desktop unlock for the login entry: only the login password goes ({})",
        if ok { "ok  " } else { "FAIL" },
        o.msg
    );
    if !ok {
        fails.push("desktop unlock");
    }
    assert_eq!(
        p["subtitle"],
        "refusal-test · refusal-test (screen and keyring)"
    );

    // A good request opens, and its value comes back; then the same bytes reopened (replay).
    let (rid, b, eph) = w.request(Kw::default());
    let o = open_in_app(&w.e, &w.ks, &rid, true);
    let p = o.prompt.clone().unwrap_or_default();
    let got = w.answer(&rid).and_then(|a| w.opened(&a, &b, &eph));
    let parsed: Option<Value> = got.as_deref().and_then(|g| serde_json::from_str(g).ok());
    let ok =
        parsed == Some(json!({"password": w.value, "otp": OTP})) && o.msg.contains("until done");
    println!(
        "{} valid lease: prompt, the whole entry back intact for the daemon ({})",
        if ok { "ok  " } else { "FAIL" },
        o.msg
    );
    if !ok {
        fails.push("valid lease");
    }
    assert_eq!(p["title"], "refusal-test: Refusals/entry");
    assert_eq!(
        p["description"],
        "refusal-test will sudo, reboot and unlock refusal-test until done (max 12 h)\n\nP2 gate: phone-side refusal test (dummy value)"
    );
    assert_eq!(
        o.msg,
        "Released Refusals/entry to refusal-test until done (encrypted for its daemon only)."
    );
    // the answered notification is removed
    assert!(w.e.prefs_snapshot().answered.contains_key(&rid));

    {
        let mut s = w.relay.st.lock().unwrap();
        let d = s.approvals.get_mut(&rid).unwrap();
        d["state"] = "open".into();
        d.as_object_mut().unwrap().remove("answer");
    }
    let o = open_in_app(&w.e, &w.ks, &rid, false);
    let ok = o.msg.contains("already answered") && o.prompt.is_none() && w.answer(&rid).is_none();
    println!(
        "{} replayed request (relay reopens it): {}",
        if ok { "ok  " } else { "FAIL" },
        o.msg
    );
    if !ok {
        fails.push("replay");
    }
    assert!(fails.is_empty(), "FAILED: {fails:?}");
}

#[test]
fn trust_pin_holds_against_a_swapped_laptop_key() {
    let w = World::new();
    // First load pins the laptop key.
    assert!(w.e.load_trust().unwrap().is_some());
    assert_eq!(w.e.prefs_snapshot().laptop_key, b64(&spki(&w.laptop)));
    // The relay now serves a document by another laptop key (naming this phone): refused.
    let evil = SigningKey::generate();
    let t = json!({"v": 1, "phone": w.ks.code(), "laptop": b64(&spki(&evil)), "daemons": {HOST: b64(&spki(&evil))}, "at": w.now}).to_string();
    w.relay.st.lock().unwrap().trust =
        Some(json!({"t": b64(t.as_bytes()), "sig": sign(&evil, t.as_bytes())}));
    assert_eq!(
        w.e.load_trust().unwrap_err(),
        "trust document not signed by the pinned laptop key"
    );
    // Signed by the pinned key but naming another laptop key: refused too.
    let t = json!({"v": 1, "phone": w.ks.code(), "laptop": b64(&spki(&evil)), "daemons": {}, "at": w.now}).to_string();
    w.relay.st.lock().unwrap().trust =
        Some(json!({"t": b64(t.as_bytes()), "sig": sign(&w.laptop, t.as_bytes())}));
    assert_eq!(
        w.e.load_trust().unwrap_err(),
        "trust document names another laptop key"
    );
    // A request then cannot be approved.
    let (rid, _, _) = w.request(Kw::default());
    let o = open_in_app(&w.e, &w.ks, &rid, false);
    assert_eq!(
        o.msg,
        "Cannot be approved: trust document names another laptop key"
    );

    // Before any pin, a document for another phone means "not enrolled".
    let w2 = World::new();
    let t =
        json!({"v": 1, "phone": "0000-0000-0000", "laptop": b64(&spki(&w2.laptop)), "daemons": {}})
            .to_string();
    w2.relay.st.lock().unwrap().trust =
        Some(json!({"t": b64(t.as_bytes()), "sig": sign(&w2.laptop, t.as_bytes())}));
    assert!(w2.e.load_trust().unwrap().is_none());
    assert!(w2.e.prefs_snapshot().laptop_key.is_empty());
    let (rid, _, _) = w2.request(Kw::default());
    assert_eq!(
        open_in_app(&w2.e, &w2.ks, &rid, false).msg,
        "Cannot be approved: this phone is not enrolled yet (enroll from your trust authority)"
    );
    // No trust document at all (404): not enrolled either.
    w2.relay.st.lock().unwrap().trust = None;
    assert!(w2.e.load_trust().unwrap().is_none());
}

#[test]
fn request_state_and_busy_checks() {
    let w = World::new();
    w.relay
        .st
        .lock()
        .unwrap()
        .blobs
        .insert(ENTRY.into(), w.blob(ENTRY, None, None, None, None));
    let (rid, _, _) = w.request(Kw::default());
    w.relay.st.lock().unwrap().approvals.get_mut(&rid).unwrap()["state"] = "withdrawn".into();
    assert_eq!(
        open_in_app(&w.e, &w.ks, &rid, false).msg,
        "Cannot be approved: this request is already withdrawn"
    );

    // One approval at a time: a second start while a prompt is up is ignored.
    let (rid, _, _) = w.request(Kw::default());
    let first = w.e.call("approveStart", &json!({"id": rid}));
    let token = first["prompt"]["token"].as_str().unwrap().to_string();
    assert_eq!(
        w.e.call("approveStart", &json!({"id": rid})),
        json!({"busy": true})
    );
    // the user cancels the prompt: the flow ends and the key material never left the Keystore
    w.e.call("approveEnd", &json!({"token": token}));
    assert!(
        w.e.call("approveStart", &json!({"id": rid}))
            .get("prompt")
            .is_some()
    );
    // a stale token cannot be used after the end
    let mut k = vec![1u8; 32];
    let r = w.e.approve_unlocked(&token, &mut k);
    assert_eq!(
        r["say"],
        "Approval failed: this approval is no longer pending"
    );
    assert!(k.iter().all(|b| *b == 0));
}

impl World {
    fn broker_blob(
        &self,
        rid: &str,
        digest: &str,
        challenge: &str,
        phone: Option<&str>,
        expires: Option<i64>,
        signer: Option<&SigningKey>,
        aad_h: Option<&[u8]>,
    ) -> Value {
        let h = json!({
            "v": 1,
            "kind": "broker",
            "phone": phone.map(str::to_string).unwrap_or_else(|| self.ks.code()),
            "id": rid,
            "digest": digest,
            "expires": expires.unwrap_or(self.now + 180_000),
        })
        .to_string()
        .into_bytes();
        let k: [u8; 32] = random_bytes();
        let n: [u8; 12] = random_bytes();
        let payload = json!({"challenge": challenge}).to_string();
        let ct = Aes256Gcm::new_from_slice(&k)
            .unwrap()
            .encrypt(
                &Nonce::from(n),
                Payload {
                    msg: payload.as_bytes(),
                    aad: &sha(aad_h.unwrap_or(&h)),
                },
            )
            .unwrap();
        let wk = self.ks.wrap(k);
        let mut signed = h.clone();
        signed.extend_from_slice(&n);
        signed.extend_from_slice(&ct);
        signed.extend_from_slice(&wk);
        json!({
            "h": b64(&h),
            "nonce": b64(&n),
            "ct": b64(&ct),
            "wk": b64(&wk),
            "sig": sign(signer.unwrap_or(&self.laptop), &signed),
        })
    }

    fn queue_broker(
        &self,
        rid: &str,
        digest: &str,
        blob: Value,
        signer: Option<&SigningKey>,
        test: bool,
        tamper: bool,
    ) -> (Vec<u8>, p256::SecretKey) {
        let eph = p256::SecretKey::generate();
        let mut r = json!({
            "v": 1,
            "id": rid,
            "kind": "broker",
            "host": HOST,
            "broker": "messenger",
            "op": "send",
            "entry": "Messenger: Send once",
            "purpose": "Recipient: Note to Self (Alice)\nExact message:\ntest broker",
            "ok": "Send once",
            "digest": digest,
            "eph": b64(eph.public_key().to_public_key_der().unwrap().as_bytes()),
            "blob": blob,
            "created": self.now,
            "expires": self.now + 180_000,
        });
        if test {
            r["test"] = true.into();
        }
        let mut b = r.to_string().into_bytes();
        let sig = sign(signer.unwrap_or(&self.daemon), &b);
        if tamper {
            b = String::from_utf8(b)
                .unwrap()
                .replace("test broker", "TEST BROKER")
                .into_bytes();
        }
        self.relay.st.lock().unwrap().approvals.insert(
            rid.to_string(),
            json!({
                "id": rid,
                "b": b64(&b),
                "sig": sig,
                "state": "open",
                "created": self.now,
                "expires": self.now + 180_000,
            }),
        );
        (b, eph)
    }
}

#[test]
fn broker_approval_and_refusals() {
    let w = World::new();
    let digest = hex(&random_bytes::<32>());
    let challenge = b64(&random_bytes::<32>());

    // 1. Valid broker request: visible in approvalsView, approvable, round-trips challenge, refuses replay.
    let rid = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid, &digest, &challenge, None, None, None, None);
    let (b, eph) = w.queue_broker(&rid, &digest, bl, None, false, false);

    let view = w.e.call("approvalsView", &json!({"auto": rid}));
    assert_eq!(view["auto"], rid.as_str());
    let card = view["cards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == rid.as_str())
        .unwrap();
    assert_eq!(card["approvable"], true);
    assert_eq!(card["approve"], "Send once");
    assert_eq!(card["purposeLabel"], "EXACT ACTION TO APPROVE");

    let o = open_in_app(&w.e, &w.ks, &rid, true);
    let p = o.prompt.expect("prompt for valid broker request");
    assert_eq!(p["title"], "Messenger: Send once");
    assert_eq!(p["subtitle"], format!("messenger · {HOST} (one-shot)"));
    assert_eq!(
        o.msg,
        format!("Approved: Messenger: Send once (one-shot, signed for {HOST} only).")
    );
    let ans = w.answer(&rid).expect("signed broker answer");
    let plain = w.opened(&ans, &b, &eph).expect("decrypted broker challenge");
    let parsed: Value = serde_json::from_str(&plain).unwrap();
    assert_eq!(parsed["challenge"], challenge.as_str());

    // Replay after reopen must be refused.
    {
        let mut s = w.relay.st.lock().unwrap();
        let d = s.approvals.get_mut(&rid).unwrap();
        d["state"] = "open".into();
        d.as_object_mut().unwrap().remove("answer");
    }
    let replay = open_in_app(&w.e, &w.ks, &rid, false);
    assert!(replay.msg.contains("already answered"));
    assert!(replay.prompt.is_none());

    // 2. Forged broker blob signature.
    let rid_bad_sig = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_bad_sig, &digest, &challenge, None, None, Some(&w.other), None);
    w.queue_broker(&rid_bad_sig, &digest, bl, None, false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_bad_sig, false);
    assert!(o.msg.contains("not signed by the laptop") && o.prompt.is_none() && w.answer(&rid_bad_sig).is_none());
    let view = w.e.call("approvalsView", &json!({}));
    let bad_card = view["cards"].as_array().unwrap().iter().find(|c| c["id"] == rid_bad_sig.as_str()).unwrap();
    assert_eq!(bad_card["approvable"], false);

    // 3. Mismatched digest in broker blob.
    let rid_bad_dig = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_bad_dig, &hex(&random_bytes::<32>()), &challenge, None, None, None, None);
    w.queue_broker(&rid_bad_dig, &digest, bl, None, false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_bad_dig, false);
    assert!(o.msg.contains("digest mismatch") && o.prompt.is_none());

    // 4. Mismatched id in broker blob.
    let rid_bad_id = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob("brk-other000000", &digest, &challenge, None, None, None, None);
    w.queue_broker(&rid_bad_id, &digest, bl, None, false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_bad_id, false);
    assert!(o.msg.contains("another request") && o.prompt.is_none());

    // 5. Wrong phone code.
    let rid_bad_phone = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_bad_phone, &digest, &challenge, Some("0000-0000-0000"), None, None, None);
    w.queue_broker(&rid_bad_phone, &digest, bl, None, false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_bad_phone, false);
    assert!(o.msg.contains("another phone key") && o.prompt.is_none());

    // 6. Expired broker blob.
    let rid_exp = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_exp, &digest, &challenge, None, Some(w.now - 1000), None, None);
    w.queue_broker(&rid_exp, &digest, bl, None, false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_exp, false);
    assert!(o.msg.contains("expired") && o.prompt.is_none());

    // 7. KeePass vault blob substituted into kind="broker".
    let rid_sub = format!("brk-{}", hex(&random_bytes::<12>()));
    let vault_bl = w.blob(ENTRY, None, None, None, None);
    w.queue_broker(&rid_sub, &digest, vault_bl, None, false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_sub, false);
    assert!(o.msg.contains("not a broker challenge") && o.prompt.is_none());

    // 8. kind="broker" with test=true refused.
    let rid_test = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_test, &digest, &challenge, None, None, None, None);
    w.queue_broker(&rid_test, &digest, bl, None, true, false);
    let o = open_in_app(&w.e, &w.ks, &rid_test, false);
    assert!(o.msg.contains("may not be a test") && o.prompt.is_none());

    // 9. Untrusted daemon signer + tampered B refused.
    let rid_evil = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_evil, &digest, &challenge, None, None, None, None);
    w.queue_broker(&rid_evil, &digest, bl, Some(&w.other), false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_evil, false);
    assert!(o.msg.starts_with("Cannot be approved:") && o.prompt.is_none());

    let rid_tamp = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_tamp, &digest, &challenge, None, None, None, None);
    w.queue_broker(&rid_tamp, &digest, bl, None, false, true);
    let o = open_in_app(&w.e, &w.ks, &rid_tamp, false);
    assert!(o.msg.starts_with("Cannot be approved:") && o.prompt.is_none());

    // 10. Wrong AAD fails decryption after fingerprint without posting an answer.
    let rid_aad = format!("brk-{}", hex(&random_bytes::<12>()));
    let bl = w.broker_blob(&rid_aad, &digest, &challenge, None, None, None, Some(b"wrong-aad"));
    w.queue_broker(&rid_aad, &digest, bl, None, false, false);
    let o = open_in_app(&w.e, &w.ks, &rid_aad, true);
    assert!(o.prompt.is_some() && o.msg.starts_with("Approval failed:") && w.answer(&rid_aad).is_none());
}

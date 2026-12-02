//! `android/test-approval.py`, ported: a test request with its own dummy blob (sealed to the
//! phone's vault key, a daemon key that is not pinned), approved with one fingerprint; the signed
//! answer verifies under the phone's answer key and the dummy value comes back intact. Also the
//! deny path (`--deny-ok`), the approvals screen, the key hand-over and the notification receipt.

mod common;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use common::*;
use p256::ecdsa::SigningKey;
use p256::elliptic_curve::Generate as _;
use p256::pkcs8::EncodePublicKey;
use perch_android::crypto::{open_answer, verify};
use perch_android::util::{b64, hex, random_bytes, unb64};
use serde_json::{Value, json};
use std::sync::Arc;

struct Setup {
    relay: Relay,
    ks: Keystore,
    host: Arc<FakeHost>,
    e: Arc<perch_android::Engine>,
    _dir: tempfile::TempDir,
}

fn setup() -> Setup {
    let relay = Relay::start();
    let ks = Keystore::new();
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(FakeHost {
        notifications_enabled: true,
        ..Default::default()
    });
    let e = engine_with(&relay, host.clone(), dir.path(), 30);
    e.remember_phone_keys(&ks.keys_json());
    Setup {
        relay,
        ks,
        host,
        e,
        _dir: dir,
    }
}

/// Queues the test request of test-approval.py; returns (id, B, eph, value).
fn queue_test_request(s: &Setup) -> (String, Vec<u8>, p256::SecretKey, String) {
    let value = format!("perch-approval-test-{}", hex(&random_bytes::<6>()));
    let now = now_ms();
    let entry = "test/perch-approval-test";
    let h = json!({"test": true, "entry": entry, "created": now, "expires": now + 3_600_000})
        .to_string()
        .into_bytes();
    let k: [u8; 32] = random_bytes();
    let n1: [u8; 12] = random_bytes();
    let ct = Aes256Gcm::new_from_slice(&k)
        .unwrap()
        .encrypt(
            &Nonce::from(n1),
            Payload {
                msg: json!({"password": value}).to_string().as_bytes(),
                aad: &sha(&h),
            },
        )
        .unwrap();
    let wk = s.ks.wrap(k);
    let eph = p256::SecretKey::generate();
    let rid = format!("test-{}", hex(&random_bytes::<8>()));
    let b = json!({"v": 1, "kind": "lease", "lease_ms": 12 * 3_600_000, "test": true, "id": rid, "host": "workstation", "worker": "",
        "entry": entry, "purpose": "End-to-end test of the fingerprint approval (dummy value, no real password)",
        "created": now, "expires": now + 3_600_000, "eph": b64(eph.public_key().to_public_key_der().unwrap().as_bytes()),
        "blob": {"h": b64(&h), "nonce": b64(&n1), "ct": b64(&ct), "wk": b64(&wk)}})
    .to_string()
    .into_bytes();
    let signer = SigningKey::generate(); // stands in for the daemon key (not pinned yet)
    s.relay.st.lock().unwrap().approvals.insert(
        rid.clone(),
        json!({"id": rid, "b": b64(&b), "sig": sign(&signer, &b), "state": "open", "created": now, "expires": now + 3_600_000}),
    );
    (rid, b, eph, value)
}

#[test]
fn test_approval_round_trip() {
    let s = setup();
    // not enrolled at all (no trust document): a test request still opens with its own blob
    let (rid, b, eph, value) = queue_test_request(&s);
    let o = open_in_app(&s.e, &s.ks, &rid, true);
    let p = o.prompt.unwrap();
    assert_eq!(p["title"], "workstation: test/perch-approval-test");
    assert_eq!(
        p["mgf"], "sha256",
        "no keys made by this build yet: the 0.16 spec"
    );
    assert_eq!(
        o.msg,
        "Released test/perch-approval-test to workstation until done (encrypted for its daemon only)."
    );

    let ans = s.relay.approval(&rid)["answer"].clone();
    let a = unb64(ans["a"].as_str().unwrap()).unwrap();
    assert!(
        verify(&s.ks.answer_spki(), &a, ans["sig"].as_str().unwrap()),
        "signed by the phone's answer key"
    );
    assert_eq!(ans["by"], "phone");
    let av: Value = serde_json::from_slice(&a).unwrap();
    assert_eq!(av["id"], rid.as_str());
    assert_eq!(
        unb64(av["bh"].as_str().unwrap()).unwrap(),
        sha(&b).to_vec(),
        "answer is for this request"
    );
    assert_eq!(av["decision"], "approve");
    let got: Value = serde_json::from_str(&open_answer(&eph, &b, &av).unwrap()).unwrap();
    assert_eq!(
        got["password"],
        value.as_str(),
        "the dummy value came back intact"
    );
    // the notification of the request is removed
    assert!(
        s.host
            .ops("cancel")
            .contains(&json!({"tag": format!("a:{rid}")}))
    );
}

#[test]
fn deny_is_signed_and_carries_no_value() {
    let s = setup();
    let (rid, b, _, _) = queue_test_request(&s);
    let d = s.e.call("denyStart", &json!({"id": rid}));
    assert_eq!(d["label"], "workstation wants test/perch-approval-test");
    let token = d["token"].as_str().unwrap();
    let sb = s.e.call("denySign", &json!({"token": token}));
    let a = unb64(sb["sign"].as_str().unwrap()).unwrap();
    let r = s.e.call(
        "answerSigned",
        &json!({"token": token, "sig": sign(&s.ks.answer, &a)}),
    );
    assert_eq!(r["say"], "Denied: test/perch-approval-test");
    let ans = s.relay.approval(&rid)["answer"].clone();
    let a = unb64(ans["a"].as_str().unwrap()).unwrap();
    assert!(verify(
        &s.ks.answer_spki(),
        &a,
        ans["sig"].as_str().unwrap()
    ));
    let av: Value = serde_json::from_slice(&a).unwrap();
    assert_eq!(av["decision"], "deny");
    assert_eq!(unb64(av["bh"].as_str().unwrap()).unwrap(), sha(&b).to_vec());
    assert!(av.get("ct").is_none() && av.get("eph").is_none());
    // the denied request is remembered too: a replay cannot be approved afterwards
    assert!(s.e.prefs_snapshot().answered.contains_key(&rid));
    assert_eq!(
        s.e.call("denyStart", &json!({"id": "nope"}))["say"],
        "Cannot be denied: HTTP 404: no such request"
    );
    // a sign-off without a pending session
    assert_eq!(
        s.e.call("answerSigned", &json!({"token": "x", "sig": "y"}))["say"],
        "Sending the answer failed: this approval is no longer pending"
    );
}

#[test]
fn approvals_screen_view() {
    let s = setup();
    let empty = s.e.call("approvalsView", &json!({}));
    assert_eq!(empty["count"], "");
    assert_eq!(empty["empty"]["title"], "No pending approvals");
    let (rid, _, _, _) = queue_test_request(&s);
    // an unreadable request is not shown
    s.relay
        .st
        .lock()
        .unwrap()
        .approvals
        .insert("zz".into(), json!({"id": "zz", "b": "!!", "state": "open"}));
    // a real request signed by nobody the (missing) trust document knows: shown, not approvable
    let b = json!({"id": "kp-x", "kind": "lease", "host": "lap", "worker": "w1", "entry": "E", "purpose": "why", "caller": "cmd --x",
                   "created": now_ms() - 5 * 60_000, "expires": now_ms() + 90 * 60_000, "lease_ms": 3_600_000})
    .to_string();
    s.relay.st.lock().unwrap().approvals.insert(
        "kp-x".into(),
        json!({"id": "kp-x", "b": b64(b.as_bytes()), "sig": "", "state": "open"}),
    );
    let v = s.e.call("approvalsView", &json!({"auto": "kp-x"}));
    assert_eq!(v["count"], "2 open");
    let cards = v["cards"].as_array().unwrap();
    let x = cards.iter().find(|c| c["id"] == "kp-x").unwrap();
    assert_eq!(
        x["bad"],
        "Cannot be approved: this phone is not enrolled yet (enroll from your trust authority)"
    );
    assert_eq!(x["approvable"], false);
    assert_eq!(x["meta"], "lap · 5 min ago");
    assert_eq!(x["wants"], "w1 may use E until done (max 1 h)");
    assert_eq!(x["caller"], "cmd --x");
    assert!(
        x["expires"]
            .as_str()
            .unwrap()
            .starts_with("expires in 1 h 29 min")
            || x["expires"] == "expires in 1 h 30 min"
    );
    assert!(
        v["auto"].is_null(),
        "a request that may not be approved is not auto-opened"
    );
    let t = cards.iter().find(|c| c["id"] == rid.as_str()).unwrap();
    assert_eq!(t["test"], "TEST · dummy value");
    assert_eq!(t["approvable"], true);
    let v = s.e.call("approvalsView", &json!({"auto": rid}));
    assert_eq!(v["auto"], rid.as_str());
}

#[test]
fn key_handover_once_per_key_pair() {
    let s = setup();
    assert_eq!(
        s.e.call("keysPlan", &json!({"ready": false, "canAuth": false}))["line"],
        "No fingerprint set up on this phone: approvals need one."
    );
    let plan =
        s.e.call("keysPlan", &json!({"ready": false, "canAuth": true}));
    assert_eq!(plan["action"], "create");
    assert_eq!(
        unb64(plan["challenge"].as_str().unwrap()).unwrap().len(),
        32
    );
    s.e.call("keysCreated", &json!({"strongbox": true}));
    assert_eq!(s.e.call("mgfSpec", &json!({}))["mgf"], "sha1");
    let mut k = s.ks.keys_json();
    k["vaultChain"] = json!(["Y2VydA=="]);
    k["device"] = "Google Pixel 9 Pro / Android 16".into();
    let line = s.e.call("keysPost", &k)["line"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(line, format!("Phone key {} · StrongBox", s.ks.code()));
    let posted = s.relay.seen("api/vault/phone");
    assert_eq!(posted.len(), 1);
    let info = &posted[0].body;
    assert_eq!(
        (info["mgf1"].as_str(), info["strongbox"].as_bool()),
        (Some("sha1"), Some(true))
    );
    assert_eq!(info["challenge"], plan["challenge"]);
    assert_eq!(info["vaultChain"], json!(["Y2VydA=="]));
    assert_eq!(info["answer"], b64(&s.ks.answer_spki()));
    // the same keys again: no second post
    s.e.call("keysPost", &k);
    assert_eq!(s.relay.seen("api/vault/phone").len(), 1);
    assert_eq!(
        s.e.call("keysPlan", &json!({"ready": true}))["action"],
        "post"
    );
    assert!(s.e.settings_state(true).contains(&line));
    assert_eq!(
        s.e.call("keysFailed", &json!({"error": "boom"}))["line"],
        "Key setup failed: boom"
    );
}

#[test]
fn approval_notification_and_receipt() {
    let s = setup();
    let ev = json!({"id": 4, "at": 1000, "kind": "approval", "tag": "a:kp-7", "title": "w wants E", "body": "why", "link": "approvals"});
    s.e.show(&ev);
    let n = s.host.wait_op("notify", 1);
    assert_eq!(n[0]["approve"]["id"], "kp-7");
    let r = s.relay.wait_seen("api/approvals/kp-7/notified", 1);
    assert_eq!(r[0].body, json!({"by": "phone", "shown": true}));
    s.e.show(&json!({"kind": "closed", "tag": "a:kp-7"}));
    assert_eq!(
        s.host.ops("cancel").last().unwrap(),
        &json!({"tag": "a:kp-7"})
    );
}

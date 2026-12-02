//! Approval protocol cryptography (see `docs/APPROVALS.md`), minus the two hardware keys in Android
//! Keystore (the shim does the RSA-OAEP unwrap of `wk` and the ECDSA signature of the answer):
//!
//! Blob: payload = AES-256-GCM(k, nonce, ct, aad = SHA-256(h)), k = the shim's unwrap of wk.
//! Answer: z = ECDH(app ephemeral, request eph); key = HKDF-SHA256(z, salt 0^32,
//! "perch-approval v1" || SHA-256(B)); ct = AES-256-GCM(key, nonce, value, aad = SHA-256(B));
//! A = JSON {v, id, decision, bh, at, eph, nonce, ct}; the shim signs A with `answer`.

use crate::util::{b64, get_str, quote, random_bytes, sha256, unb64, wipe};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use p256::PublicKey;
use p256::ecdh::EphemeralSecret;
use p256::ecdsa::{DerSignature, VerifyingKey, signature::Verifier};
use p256::elliptic_curve::Generate as _;
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use serde_json::Value;
use sha2::Sha256;

pub const INFO: &[u8] = b"perch-approval v1";

/// SHA256withECDSA (DER) over `data` by the P-256 SPKI key `spki`; false on any malformed input.
pub fn verify(spki: &[u8], data: &[u8], sig_b64: &str) -> bool {
    let Ok(sig) = unb64(sig_b64) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_public_key_der(spki) else {
        return false;
    };
    let Ok(sig) = DerSignature::try_from(sig.as_slice()) else {
        return false;
    };
    vk.verify(data, &sig).is_ok()
}

/// AES-256-GCM with a 12-byte nonce; errors carry no detail beyond "does not open".
fn gcm_open(key: &[u8], nonce: &[u8], ct: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
    if key.len() != 32 {
        return Err(format!("the unwrapped key has {} bytes, not 32", key.len()));
    }
    let nonce: [u8; 12] = nonce
        .try_into()
        .map_err(|_| format!("nonce of {} bytes, not 12", nonce.len()))?;
    let c = Aes256Gcm::new_from_slice(key).map_err(|_| "bad key".to_string())?;
    c.decrypt(&Nonce::from(nonce), Payload { msg: ct, aad })
        .map_err(|_| "the payload does not decrypt (GCM tag mismatch)".to_string())
}

/// `Vault.openBlob` after the fingerprint: `k` is the key the Keystore unwrapped from `wk`.
/// Returns the payload object.
pub fn open_blob(k: &[u8], blob: &Value) -> Result<Value, String> {
    let h = unb64(&get_str(blob, "h")?)?;
    let nonce = unb64(&get_str(blob, "nonce")?)?;
    let ct = unb64(&get_str(blob, "ct")?)?;
    let mut payload = gcm_open(k, &nonce, &ct, &sha256(&h))?;
    let v: Result<Value, _> = serde_json::from_slice(&payload);
    wipe(&mut payload);
    match v {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err("the payload is not a JSON object".into()),
    }
}

/// `Vault.answer` without the signature: the exact bytes A the shim signs with the `answer` key.
/// `value` None = deny.
pub fn answer_bytes(b: &[u8], id: &str, value: Option<&str>, at: i64) -> Result<Vec<u8>, String> {
    let bh = sha256(b);
    // Insertion order like org.json's JSONObject on Android.
    let mut a = format!(
        "{{\"v\":1,\"id\":{},\"decision\":\"{}\",\"bh\":{},\"at\":{at}",
        quote(id),
        if value.is_some() { "approve" } else { "deny" },
        quote(&b64(&bh)),
    );
    if let Some(value) = value {
        let req: Value = serde_json::from_slice(b).map_err(|e| e.to_string())?;
        let theirs = PublicKey::from_public_key_der(&unb64(&get_str(&req, "eph")?)?)
            .map_err(|_| "the request's eph is not a P-256 public key".to_string())?;
        let mine = EphemeralSecret::generate();
        let shared = mine.diffie_hellman(&theirs);
        let mut info = INFO.to_vec();
        info.extend_from_slice(&bh);
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(Some(&[0u8; 32]), shared.raw_secret_bytes())
            .expand(&info, &mut key)
            .map_err(|_| "hkdf".to_string())?;
        drop(shared); // zeroized on drop
        let nonce: [u8; 12] = random_bytes();
        let ct = Aes256Gcm::new_from_slice(&key)
            .map_err(|_| "bad key".to_string())?
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: value.as_bytes(),
                    aad: &bh,
                },
            )
            .map_err(|_| "encrypt".to_string())?;
        wipe(&mut key);
        let eph = mine
            .public_key()
            .to_public_key_der()
            .map_err(|_| "spki".to_string())?;
        a.push_str(&format!(
            ",\"eph\":{},\"nonce\":{},\"ct\":{}",
            quote(&b64(eph.as_bytes())),
            quote(&b64(&nonce)),
            quote(&b64(&ct))
        ));
    }
    a.push('}');
    Ok(a.into_bytes())
}

/// The body posted to `api/approvals/<id>/answer`.
pub fn answer_body(a: &[u8], sig_b64: &str) -> Value {
    serde_json::json!({"a": b64(a), "sig": sig_b64, "by": "phone"})
}

/// For tests and the daemon side: opens a sealed answer with the request's ephemeral secret.
pub fn open_answer(eph: &p256::SecretKey, b: &[u8], a: &Value) -> Result<String, String> {
    let bh = sha256(b);
    let theirs = PublicKey::from_public_key_der(&unb64(&get_str(a, "eph")?)?)
        .map_err(|_| "eph".to_string())?;
    let shared = p256::ecdh::diffie_hellman(eph.to_nonzero_scalar(), theirs.as_affine());
    let mut info = INFO.to_vec();
    info.extend_from_slice(&bh);
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, shared.raw_secret_bytes())
        .expand(&info, &mut key)
        .map_err(|_| "hkdf".to_string())?;
    let v = gcm_open(
        &key,
        &unb64(&get_str(a, "nonce")?)?,
        &unb64(&get_str(a, "ct")?)?,
        &bh,
    )?;
    String::from_utf8(v).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{SigningKey, signature::Signer};

    #[test]
    fn verify_rejects_garbage() {
        let sk = SigningKey::generate();
        let spki = p256::PublicKey::from(sk.verifying_key())
            .to_public_key_der()
            .unwrap();
        let sig: DerSignature = sk.sign(b"data");
        assert!(verify(spki.as_bytes(), b"data", &b64(sig.as_bytes())));
        assert!(!verify(spki.as_bytes(), b"datA", &b64(sig.as_bytes())));
        assert!(!verify(b"not a key", b"data", &b64(sig.as_bytes())));
        assert!(!verify(spki.as_bytes(), b"data", "%%%"));
    }

    #[test]
    fn answer_round_trip_and_deny() {
        let eph = p256::SecretKey::generate();
        let spki = eph.public_key().to_public_key_der().unwrap();
        let b = serde_json::to_vec(&serde_json::json!({"id": "kp-1", "eph": b64(spki.as_bytes())}))
            .unwrap();
        let a = answer_bytes(&b, "kp-1", Some("s3cret"), 123).unwrap();
        let av: Value = serde_json::from_slice(&a).unwrap();
        assert_eq!(av["decision"], "approve");
        assert_eq!(av["bh"], b64(&sha256(&b)));
        assert_eq!(open_answer(&eph, &b, &av).unwrap(), "s3cret");
        // a different request's bytes do not open it (AAD + HKDF info bind B)
        assert!(open_answer(&eph, b"other", &av).is_err());
        let d = answer_bytes(&b, "kp-1", None, 5).unwrap();
        assert_eq!(
            String::from_utf8(d).unwrap(),
            format!(
                "{{\"v\":1,\"id\":\"kp-1\",\"decision\":\"deny\",\"bh\":{},\"at\":5}}",
                quote(&b64(&sha256(&b)))
            )
        );
    }

    #[test]
    fn blob_opens_only_with_its_header() {
        let k = [7u8; 32];
        let h = b"{\"v\":1}";
        let n = [1u8; 12];
        let ct = Aes256Gcm::new_from_slice(&k)
            .unwrap()
            .encrypt(
                &Nonce::from(n),
                Payload {
                    msg: b"{\"password\":\"x\"}",
                    aad: &sha256(h),
                },
            )
            .unwrap();
        let blob = serde_json::json!({"h": b64(h), "nonce": b64(&n), "ct": b64(&ct)});
        assert_eq!(open_blob(&k, &blob).unwrap()["password"], "x");
        let other = serde_json::json!({"h": b64(b"{}"), "nonce": b64(&n), "ct": b64(&ct)});
        assert!(open_blob(&k, &other).is_err());
        assert!(open_blob(&[7u8; 16], &blob).is_err());
    }
}

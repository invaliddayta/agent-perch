# Biometric Approval Relay Protocol

Perch includes an optional, zero-trust approval relay (`crates/perch-approvals`, `/api/vault/*`, `/api/approvals/*`, `/api/leases/*`) paired with the companion Android app (`crates/perch-android`).

**Core invariant (post-enrollment):** Once your phone has pinned your trust authority key, the Perch server is treated as an **untrusted relay**. It never receives plaintext secrets, cannot forge approval requests, cannot forge approvals, and cannot trick the phone into decrypting a secret for the wrong host or entry.

## Actors

1. **Phone (Approver):** Generates two hardware-backed non-exportable keys in Android Keystore (StrongBox when available, TEE fallback):
   - `vault` — RSA-2048 OAEP key requiring biometric authentication on every unwrap.
   - `answer` — P-256 ECDSA signing key.
2. **Trust Authority (e.g., your laptop / secret manager):** Holds a P-256 ECDSA signing key. Publishes the signed trust document and seals per-entry secret blobs to the phone's `vault` public key.
3. **Approval Daemon(s):** One or more host daemons (each with its own P-256 ECDSA key listed in the trust document) that queue signed requests when an agent needs a temporary credential lease or one-shot action approval.
4. **Perch Server (Relay):** Stores and forwards opaque signed/encrypted JSON blobs and pushes notifications over `/api/push`.

## Cryptographic Flow

### 1. Phone Key Registration
When the Android app's Approvals screen opens, it posts its public keys to `POST /api/vault/phone`:
```json
{
  "vault": "<base64 SPKI DER RSA-2048>",
  "answer": "<base64 SPKI DER P-256>",
  "mgf1": "sha1",
  "strongbox": true,
  "device": "Pixel ...",
  "challenge": "<attestation challenge>"
}
```
The phone's short verification code (`XXXX-XXXX-XXXX`) is the first 6 bytes of `SHA-256(vault_der || answer_der)` formatted in uppercase hex.

### 2. Enrollment (Trust Document — First-Use TOFU Caveat)
Your trust authority verifies the phone code out-of-band, constructs a trust document `T`, signs the raw UTF-8 JSON bytes with its P-256 key, and posts `{ "t": b64(T), "sig": b64(ecdsa_der) }` to `POST /api/vault/trust`:
```json
{
  "v": 1,
  "phone": "ABCD-1234-EF56",
  "laptop": "<base64 SPKI DER of trust authority>",
  "daemons": {
    "workstation": "<base64 SPKI DER of host daemon>"
  },
  "unlock": {
    "laptop": "Ops/laptop"
  },
  "at": 1735689600000
}
```

> **First-use (TOFU) caveat:** The phone automatically pins the first valid trust document naming its code with no interactive confirmation prompt. An active MITM or compromised relay *during initial enrollment* could present a different authority key. Always compare the pinned authority code shown in the Android app against your trust authority's public key before approving any request. Every subsequent trust document must verify under the pinned key, so the untrusted-relay guarantee holds strictly after enrollment.

### 3. Sealed Entry Blobs
Your trust authority encrypts each exportable secret entry under a fresh random 256-bit AES-GCM key:
- Header `H`: `{ "v": 1, "phone": code, "path": entry, "attrs": ["password"], "exported": ms, "expires": ms }`
- `ct = AES-256-GCM(key, nonce, plaintext_json, aad = SHA-256(H))`
- `wk = RSA-OAEP-SHA256(vault_pub, key)` (MGF1 digest matches `phone.mgf1`)
- `sig = ECDSA-P256-SHA256(authority_sk, H || nonce || ct || wk)`

Blobs are uploaded via `POST /api/vault/blobs` as `{ "blobs": { "<entry>": { h, nonce, ct, wk, sig } } }`.

### 4. Request, Biometric Approval, and Encrypted Answer
1. A host daemon generates an ephemeral P-256 keypair `eph_daemon`, builds request JSON `B` (`kind`: `"lease"`, `"desktop-unlock"`, or `"broker"`), signs `B` with its daemon P-256 key, and posts `{ "b": b64(B), "sig": b64(sig) }` to `POST /api/approvals`.
2. The daemon long-polls `GET /api/approvals/<id>?wait=55`.
3. The phone receives a push notification, fetches `B` and the sealed blob, and runs **17 client-side refusal checks** (exercised in `crates/perch-android/tests/refusals.rs`) before showing `BiometricPrompt` (signature verification against `T.daemons[host]`, expiry, replay store, allowed `kind`, `lease_ms <= 12 h`, trust-authority signature on blob, matching phone code, matching entry path, blob expiry, `desktop-unlock` host/entry binding, broker challenge digest binding).
4. After fingerprint/biometric authentication unlocks the Keystore `vault` key:
   - Unwraps `wk` -> decrypts `ct` with `aad = SHA-256(H)`.
   - Generates ephemeral P-256 keypair `eph_phone`, computes `z = ECDH(eph_phone, eph_daemon)`, derives `aes_key = HKDF-SHA256(ikm=z, salt=None, info="perch-approval v1" || SHA-256(B))`.
   - Encrypts the released value with `AES-256-GCM(aes_key, nonce, value, aad = SHA-256(B))`.
   - Signs answer JSON `A` (binding `id`, `bh = SHA-256(B)`, `decision`, `eph`, `nonce`, `ct`) with the hardware `answer` key and posts `{ "a": b64(A), "sig": b64(sig), "by": "phone" }` to `POST /api/approvals/<id>/answer`.
5. The daemon verifies `sig` against the phone's `answer` key, checks `A.id` and `A.bh == SHA-256(B)`, derives the same HKDF key, and decrypts the value.

## Reference Client

See [`examples/approval-client.py`](../examples/approval-client.py) for a complete, standalone Python implementation covering `enroll`, `seal`, and `request`:

```bash
python3 examples/approval-client.py enroll  --server https://perch.example.com --host devbox
python3 examples/approval-client.py seal    --server https://perch.example.com --entry Ops/Deploy --secret s3cr3t
python3 examples/approval-client.py request --server https://perch.example.com --host devbox --entry Ops/Deploy --purpose "Deploy v1.2"
```

#!/usr/bin/env python3
"""Minimal reference client for Agent Perch's end-to-end encrypted approval relay.

Demonstrates how any external trust authority or credential/action daemon integrates
with Perch's relay endpoints (/api/vault/* and /api/approvals/*) without coupling
Perch to any specific password manager or secret store.

Requirements:
    pip install cryptography  (or run with: uv run --with cryptography examples/approval-client.py ...)

Subcommands:
    enroll   Fetch the Android app's public keys from /api/vault/phone, generate local
             P-256 trust-authority + daemon keys (stored in --keys), and publish a
             signed trust document to POST /api/vault/trust.

    seal     Seal one or more secret entries to the phone's RSA-OAEP vault key, sign
             them with the trust-authority key, and upload via POST /api/vault/blobs.

    request  Queue a signed lease approval request via POST /api/approvals, long-poll
             GET /api/approvals/<id>?wait=55, verify the phone's P-256 ECDSA signature,
             and decrypt the returned secret using ECDH P-256 + HKDF-SHA256 + AES-256-GCM.

Example:
    python3 examples/approval-client.py enroll  --server https://perch.example.com --host devbox
    python3 examples/approval-client.py seal    --server https://perch.example.com --entry Ops/Deploy --secret s3cr3t
    python3 examples/approval-client.py request --server https://perch.example.com --host devbox --entry Ops/Deploy --purpose "Deploy v1.2"
"""

import argparse
import base64
import hashlib
import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def unb64(text: str) -> bytes:
    return base64.b64decode(text)


def sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def spki_der(key: ec.EllipticCurvePrivateKey) -> bytes:
    return key.public_key().public_bytes(
        serialization.Encoding.DER,
        serialization.PublicFormat.SubjectPublicKeyInfo,
    )


def sign_ecdsa(key: ec.EllipticCurvePrivateKey, message: bytes) -> str:
    return b64(key.sign(message, ec.ECDSA(hashes.SHA256())))


def phone_code(vault_der: bytes, answer_der: bytes) -> str:
    digest = sha256(vault_der + answer_der)[:6].hex().upper()
    return f"{digest[0:4]}-{digest[4:8]}-{digest[8:12]}"


def api(server: str, path: str, body: dict | None = None, timeout: int = 70) -> dict:
    url = server.rstrip("/") + "/" + path.lstrip("/")
    data = None if body is None else json.dumps(body).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        headers={"content-type": "application/json"},
        method="GET" if body is None else "POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            return json.loads(raw) if raw else {}
    except urllib.error.HTTPError as err:
        detail = err.read().decode("utf-8", errors="replace").strip()
        raise SystemExit(f"HTTP {err.code} on {path}: {detail}") from None


def load_or_create_keys(path: Path) -> tuple[ec.EllipticCurvePrivateKey, ec.EllipticCurvePrivateKey]:
    if path.exists():
        raw = json.loads(path.read_text(encoding="utf-8"))
        authority = serialization.load_pem_private_key(raw["authority"].encode("ascii"), password=None)
        daemon = serialization.load_pem_private_key(raw["daemon"].encode("ascii"), password=None)
        return authority, daemon
    authority = ec.generate_private_key(ec.SECP256R1())
    daemon = ec.generate_private_key(ec.SECP256R1())
    pem = lambda k: k.private_bytes(
        serialization.Encoding.PEM,
        serialization.PrivateFormat.PKCS8,
        serialization.NoEncryption(),
    ).decode("ascii")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"authority": pem(authority), "daemon": pem(daemon)}, indent=2) + "\n", encoding="utf-8")
    os.chmod(path, 0o600)
    return authority, daemon


def cmd_enroll(args: argparse.Namespace) -> None:
    authority, daemon = load_or_create_keys(Path(args.keys))
    phone = api(args.server, "api/vault/phone")
    vault_der = unb64(phone["vault"])
    answer_der = unb64(phone["answer"])
    code = phone_code(vault_der, answer_der)

    trust_doc = {
        "v": 1,
        "phone": code,
        "laptop": b64(spki_der(authority)),
        "daemons": {args.host: b64(spki_der(daemon))},
        "unlock": {},
        "at": int(time.time() * 1000),
    }
    trust_bytes = json.dumps(trust_doc, separators=(",", ":")).encode("utf-8")
    payload = {"t": b64(trust_bytes), "sig": sign_ecdsa(authority, trust_bytes)}
    if args.force:
        payload["force"] = True
    api(args.server, "api/vault/trust", payload)
    print(f"Enrolled phone {code} ({phone.get('device', 'unknown device')}) for host '{args.host}'")


def cmd_seal(args: argparse.Namespace) -> None:
    authority, _ = load_or_create_keys(Path(args.keys))
    phone = api(args.server, "api/vault/phone")
    vault_der = unb64(phone["vault"])
    answer_der = unb64(phone["answer"])
    code = phone_code(vault_der, answer_der)
    vault_pub = serialization.load_der_public_key(vault_der)
    mgf_hash = hashes.SHA256() if phone.get("mgf1") == "sha256" else hashes.SHA1()

    now = int(time.time() * 1000)
    header = {
        "v": 1,
        "phone": code,
        "path": args.entry,
        "attrs": ["password"],
        "exported": now,
        "expires": now + args.ttl_days * 86_400_000,
    }
    h_bytes = json.dumps(header, separators=(",", ":")).encode("utf-8")
    blob_key = AESGCM.generate_key(256)
    nonce = secrets.token_bytes(12)
    plaintext = json.dumps({"password": args.secret}).encode("utf-8")
    ct = AESGCM(blob_key).encrypt(nonce, plaintext, sha256(h_bytes))
    wk = vault_pub.encrypt(
        blob_key,
        padding.OAEP(mgf=padding.MGF1(mgf_hash), algorithm=hashes.SHA256(), label=None),
    )
    sig = sign_ecdsa(authority, h_bytes + nonce + ct + wk)

    blob = {
        "h": b64(h_bytes),
        "nonce": b64(nonce),
        "ct": b64(ct),
        "wk": b64(wk),
        "sig": sig,
    }
    api(args.server, "api/vault/blobs", {"blobs": {args.entry: blob}})
    print(f"Uploaded sealed blob for '{args.entry}' (valid {args.ttl_days}d for phone {code})")


def cmd_request(args: argparse.Namespace) -> None:
    _, daemon = load_or_create_keys(Path(args.keys))
    phone = api(args.server, "api/vault/phone")
    answer_pub = serialization.load_der_public_key(unb64(phone["answer"]))

    eph = ec.generate_private_key(ec.SECP256R1())
    now = int(time.time() * 1000)
    rid = "req-" + secrets.token_hex(8)
    req_doc = {
        "v": 1,
        "kind": "lease",
        "id": rid,
        "host": args.host,
        "worker": args.worker,
        "session": f"perch:{args.worker}@{args.host}" if args.worker else "",
        "entry": args.entry,
        "lease_ms": min(args.lease_hours, 12) * 3_600_000,
        "purpose": args.purpose,
        "caller": "approval-client.py",
        "created": now,
        "expires": now + args.wait * 1000,
        "nonce": secrets.token_hex(16),
        "eph": b64(spki_der(eph)),
    }
    req_bytes = json.dumps(req_doc, separators=(",", ":")).encode("utf-8")
    api(args.server, "api/approvals", {"b": b64(req_bytes), "sig": sign_ecdsa(daemon, req_bytes)})
    print(f"Queued approval request {rid} for '{args.entry}'; waiting up to {args.wait}s...")

    deadline = time.time() + args.wait
    state = {}
    while time.time() < deadline:
        wait_s = max(1, min(55, int(deadline - time.time())))
        state = api(args.server, f"api/approvals/{rid}?wait={wait_s}", timeout=wait_s + 15)
        if state.get("state") != "open":
            break

    if state.get("state") == "open":
        api(args.server, f"api/approvals/{rid}/withdraw", {})
        raise SystemExit("Timed out waiting for approval (request withdrawn)")

    ans = state.get("answer")
    if not ans:
        raise SystemExit(f"Request closed without an answer: state={state.get('state')}")

    ans_bytes = unb64(ans["a"])
    answer_pub.verify(unb64(ans["sig"]), ans_bytes, ec.ECDSA(hashes.SHA256()))
    ans_doc = json.loads(ans_bytes)
    if ans_doc.get("id") != rid or unb64(ans_doc["bh"]) != sha256(req_bytes):
        raise SystemExit("Refused: signed answer does not match this request")

    decision = ans_doc.get("decision")
    print(f"Verified phone signature: decision={decision} (by={ans.get('by')})")
    if decision != "approve":
        raise SystemExit(1)

    peer_eph = serialization.load_der_public_key(unb64(ans_doc["eph"]))
    shared = eph.exchange(ec.ECDH(), peer_eph)
    aes_key = HKDF(
        algorithm=hashes.SHA256(),
        length=32,
        salt=None,
        info=b"perch-approval v1" + sha256(req_bytes),
    ).derive(shared)
    plaintext = AESGCM(aes_key).decrypt(unb64(ans_doc["nonce"]), unb64(ans_doc["ct"]), sha256(req_bytes))
    secret_obj = json.loads(plaintext.decode("utf-8"))
    print(f"Decrypted entry keys: {sorted(secret_obj.keys())} (secret length={len(secret_obj.get('password', ''))})")


def main() -> None:
    parser = argparse.ArgumentParser(description="Reference approval relay client for Agent Perch")
    parser.add_argument("--server", required=True, help="Perch server URL (e.g. https://perch.example.com)")
    parser.add_argument(
        "--keys",
        default=str(Path.home() / ".config" / "perch-approval-client" / "keys.json"),
        help="Path to local authority/daemon P-256 keypair file (mode 0600)",
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_enroll = sub.add_parser("enroll", help="Enroll the phone by publishing a signed trust document")
    p_enroll.add_argument("--host", default=os.uname().nodename, help="Host name bound to the daemon key")
    p_enroll.add_argument("--force", action="store_true", help="Overwrite an existing trust document on the relay")
    p_enroll.set_defaults(fn=cmd_enroll)

    p_seal = sub.add_parser("seal", help="Seal a secret entry to the phone's vault key and upload it")
    p_seal.add_argument("--entry", required=True, help="Logical entry path (e.g. Ops/Deploy)")
    p_seal.add_argument("--secret", required=True, help="Secret value to seal")
    p_seal.add_argument("--ttl-days", type=int, default=30, help="Blob validity in days (default: 30)")
    p_seal.set_defaults(fn=cmd_seal)

    p_req = sub.add_parser("request", help="Queue an approval request and decrypt the approved secret")
    p_req.add_argument("--host", default=os.uname().nodename, help="Requesting host name (must match trust doc)")
    p_req.add_argument("--worker", default=os.environ.get("PERCH_NAME", "demo"), help="Worker name")
    p_req.add_argument("--entry", required=True, help="Logical entry path to request")
    p_req.add_argument("--purpose", default="Manual approval test", help="Human-readable reason shown on phone")
    p_req.add_argument("--lease-hours", type=int, default=1, help="Lease duration in hours (max 12)")
    p_req.add_argument("--wait", type=int, default=120, help="Seconds to wait for approval")
    p_req.set_defaults(fn=cmd_request)

    args = parser.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()

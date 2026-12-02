#!/usr/bin/env -S uv run --quiet --script
# /// script
# dependencies = ["cryptography>=42"]
# ///
"""End-to-end check of a fingerprint approval with a dummy value (no real password involved).

Queues a request for `test/perch-approval-test` on the perch relay, with the dummy value sealed
to the phone's vault key the way a trust authority seals real entries. The phone shows it,
the user approves with a fingerprint, and this script checks the signed answer and decrypts the
value sent to its one-time key. Exit 0 = the value came back intact.

    android/test-approval.py [--server https://perch.example.org/] [--wait 600] [--deny-ok]
"""
import argparse, base64, hashlib, json, os, secrets, sys, time, urllib.error, urllib.request
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

b64 = lambda b: base64.b64encode(b).decode()
unb64 = base64.b64decode
sha = lambda b: hashlib.sha256(b).digest()


def server_default():
    try:
        return open(os.path.expanduser("~/.perch/app-dist/server")).read().strip()
    except OSError:
        return "http://127.0.0.1:4320/"


def call(base, path, body=None, timeout=70):
    req = urllib.request.Request(base.rstrip("/") + "/" + path, data=None if body is None else json.dumps(body).encode(),
                                 headers={"content-type": "application/json"}, method="GET" if body is None else "POST")
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", default=server_default())
    ap.add_argument("--wait", type=int, default=600, help="seconds to wait for the answer")
    ap.add_argument("--mgf1", default="sha1", choices=["sha1", "sha256"],
                    help="OAEP MGF1 digest to seal with (sha1 = default; sha256 only for legacy keys "
                         "created with app 0.16 on software KeyMint)")
    ap.add_argument("--deny-ok", action="store_true", help="a signed deny also passes")
    a = ap.parse_args()

    end = time.time() + a.wait
    while True:  # the app posts its keys the first time its Approvals screen opens
        try:
            phone = call(a.server, "api/vault/phone")
            break
        except urllib.error.HTTPError as e:
            if e.code != 404 or time.time() > end:
                raise
            time.sleep(10)
    vault = serialization.load_der_public_key(unb64(phone["vault"]))
    answer_key = serialization.load_der_public_key(unb64(phone["answer"]))
    code = sha(unb64(phone["vault"]) + unb64(phone["answer"]))[:6].hex().upper()
    print(f"phone keys {code[0:4]}-{code[4:8]}-{code[8:12]}  strongbox={phone.get('strongbox')}  mgf1={phone.get('mgf1')}  {phone.get('device', '')}")

    value = "perch-approval-test-" + secrets.token_hex(6)
    now = int(time.time() * 1000)
    entry = "test/perch-approval-test"
    # The blob, as the laptop export will make it.
    h = json.dumps({"test": True, "entry": entry, "created": now, "expires": now + 3600_000}).encode()
    k, n1 = AESGCM.generate_key(256), secrets.token_bytes(12)
    ct = AESGCM(k).encrypt(n1, json.dumps({"password": value}).encode(), sha(h))
    mgf = hashes.SHA256() if a.mgf1 == "sha256" else hashes.SHA1()  # default SHA-1 (Vault.vaultCipher)
    wk = vault.encrypt(k, padding.OAEP(mgf=padding.MGF1(mgf), algorithm=hashes.SHA256(), label=None))
    # The request with this run's one-time key.
    eph = ec.generate_private_key(ec.SECP256R1())
    eph_pub = eph.public_key().public_bytes(serialization.Encoding.DER, serialization.PublicFormat.SubjectPublicKeyInfo)
    rid = "test-" + secrets.token_hex(8)
    B = json.dumps({"v": 1, "kind": "lease", "lease_ms": 12 * 3600_000, "test": True, "id": rid, "host": os.uname().nodename, "worker": os.environ.get("PERCH_NAME", ""),
                    "entry": entry, "purpose": "End-to-end test of the fingerprint approval (dummy value, no real password)",
                    "created": now, "expires": now + 3600_000, "eph": b64(eph_pub),
                    "blob": {"h": b64(h), "nonce": b64(n1), "ct": b64(ct), "wk": b64(wk)}}).encode()
    signer = ec.generate_private_key(ec.SECP256R1())  # stands in for the daemon key (not pinned yet)
    call(a.server, "api/approvals", {"b": b64(B), "sig": b64(signer.sign(B, ec.ECDSA(hashes.SHA256())))})
    print(f"queued {rid}; waiting up to {a.wait} s for the phone")

    while True:
        st = call(a.server, f"api/approvals/{rid}?wait=55")
        if st["state"] != "open" or time.time() > end:
            break
    if st["state"] == "open":
        call(a.server, f"api/approvals/{rid}/withdraw", {})
        sys.exit("no answer in time (withdrawn)")
    ans = st.get("answer")
    if not ans:
        sys.exit(f"ended without an answer: {st['state']}")
    A = unb64(ans["a"])
    answer_key.verify(unb64(ans["sig"]), A, ec.ECDSA(hashes.SHA256()))  # raises if forged
    A = json.loads(A)
    assert A["id"] == rid and unb64(A["bh"]) == sha(B), "answer is for another request"
    print(f"signed answer from the phone key: {A['decision']} (by {ans['by']})")
    if A["decision"] != "approve":
        sys.exit(0 if a.deny_ok else 1)
    z = eph.exchange(ec.ECDH(), serialization.load_der_public_key(unb64(A["eph"])))
    key = HKDF(hashes.SHA256(), 32, salt=None, info=b"perch-approval v1" + sha(B)).derive(z)
    got = json.loads(AESGCM(key).decrypt(unb64(A["nonce"]), unb64(A["ct"]), sha(B)))["password"]  # a lease: the whole entry
    if got != value:
        sys.exit("decrypted value differs")
    print(f"OK: the dummy value came back intact ({len(got)} chars), released by one fingerprint")


main()

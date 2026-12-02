#!/usr/bin/env -S uv run --quiet --script
# /// script
# dependencies = ["cryptography>=42"]
# ///
"""The phone's own cryptographic checks against a lying relay, on the emulator.

Plays trust authority and approval daemon against a TEST perch (never a live one): publishes a trust
document (the emulator app pins this script's trust-authority key the first time), then queues one
request per attack and opens it in the app the way Approve does (MainActivity, extra "approve"). Each
attack must end in "Cannot be approved: …" without a fingerprint prompt and without an answer.
Cases that need the relay to lie are written straight into the test perch's files (--perch-home).
Two good requests (a real-style one and a replay of it) check that a valid request does open, that
its value comes back intact, and that the same signed request reopened gets no second answer.

    android/test-refusals.py --server https://host:4331/ --perch-home /tmp/perch-uitest

The emulator needs a fingerprint (android/emulator.sh, `adb emu finger touch 1`). Keys are kept in
--keys so the phone's pin holds across runs (a new key: `pm clear org.agentperch.app`).
"""
import argparse, base64, hashlib, json, os, secrets, subprocess, sys, time, urllib.error, urllib.request
from pathlib import Path
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

b64 = lambda b: base64.b64encode(b).decode()
unb64 = base64.b64decode
sha = lambda b: hashlib.sha256(b).digest()
HOST, ENTRY = "refusal-test", "Refusals/entry"
OTP = "otpauth://totp/x?secret=JBSWY3DPEHPK3PXP"
spki = lambda k: k.public_key().public_bytes(serialization.Encoding.DER, serialization.PublicFormat.SubjectPublicKeyInfo)
sign = lambda k, m: b64(k.sign(m, ec.ECDSA(hashes.SHA256())))


def call(base, path, body=None):
    req = urllib.request.Request(base.rstrip("/") + "/" + path, data=None if body is None else json.dumps(body).encode(),
                                 headers={"content-type": "application/json"}, method="GET" if body is None else "POST")
    try:
        with urllib.request.urlopen(req, timeout=70) as r:
            return json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:  # an ended request cannot be withdrawn: fine here
        return {"error": e.read().decode()[:200]}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True)
    ap.add_argument("--perch-home", required=True, help="the test perch's PERCH_HOME (for the lying-relay cases)")
    ap.add_argument("--adb", default=str(Path(__file__).parent / "emulator.sh") + " adb")
    ap.add_argument("--keys", default="/tmp/perch-refusals-keys.json")
    a = ap.parse_args()
    if a.perch_home.rstrip("/").endswith("/.perch"):
        sys.exit("refusing to run against default ~/.perch; pass an isolated test --perch-home")
    home = Path(a.perch_home)
    adb = lambda *x: subprocess.run(a.adb.split() + list(x), capture_output=True, text=True).stdout

    kf = Path(a.keys)
    if kf.exists():
        k = json.loads(kf.read_text())
        laptop, daemon = (serialization.load_pem_private_key(k[n].encode(), None) for n in ("laptop", "daemon"))
    else:
        laptop, daemon = ec.generate_private_key(ec.SECP256R1()), ec.generate_private_key(ec.SECP256R1())
        pem = lambda x: x.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()).decode()
        kf.write_text(json.dumps({"laptop": pem(laptop), "daemon": pem(daemon)}))
    other = ec.generate_private_key(ec.SECP256R1())

    phone = call(a.server, "api/vault/phone")
    vault = serialization.load_der_public_key(unb64(phone["vault"]))
    answer_key = serialization.load_der_public_key(unb64(phone["answer"]))
    h6 = sha(unb64(phone["vault"]) + unb64(phone["answer"]))[:6].hex().upper()
    code = f"{h6[0:4]}-{h6[4:8]}-{h6[8:12]}"
    mgf = hashes.SHA256() if phone.get("mgf1") == "sha256" else hashes.SHA1()
    print(f"phone {code} ({phone.get('device', '')}); test perch {a.server}")

    T = json.dumps({"v": 1, "phone": code, "laptop": b64(spki(laptop)), "daemons": {HOST: b64(spki(daemon))}, "unlock": {HOST: ENTRY},
                    "at": int(time.time() * 1000)}).encode()
    call(a.server, "api/vault/trust", {"t": b64(T), "sig": sign(laptop, T), "force": True})

    now = int(time.time() * 1000)
    value = "refusal-test-" + secrets.token_hex(6)

    def blob(path=ENTRY, phone_code=code, expires=now + 3600_000, signer=laptop, aad_h=None):
        h = json.dumps({"v": 1, "phone": phone_code, "path": path, "attrs": ["password", "totp"], "exported": now, "expires": expires}).encode()
        key, n = AESGCM.generate_key(256), secrets.token_bytes(12)
        ct = AESGCM(key).encrypt(n, json.dumps({"password": value, "otp": OTP}).encode(), sha(aad_h or h))
        wk = vault.encrypt(key, padding.OAEP(mgf=padding.MGF1(mgf), algorithm=hashes.SHA256(), label=None))
        return {"h": b64(h), "nonce": b64(n), "ct": b64(ct), "wk": b64(wk), "sig": sign(signer, h + n + ct + wk)}

    def put_blobs(blobs):  # the relay's file, as a lying relay would serve it
        f = home / "vault" / "blobs.json"
        f.write_text(json.dumps({**json.loads(f.read_text() if f.exists() else "{}"), **blobs}))

    def request(entry=ENTRY, host=HOST, expires=None, signer=daemon, tamper=False, kind="lease", test=False, extra=None):
        eph = ec.generate_private_key(ec.SECP256R1())
        rid = "kp-" + secrets.token_hex(8)
        r = {"v": 1, "kind": kind, "id": rid, "host": host, "worker": "refusal-test", "session": "perch:refusal-test@" + host,
             "entry": entry, "lease_ms": 12 * 3600_000, "purpose": "P2 gate: phone-side refusal test (dummy value)", "caller": "test-refusals",
             "created": now, "expires": expires or now + 3600_000, "nonce": secrets.token_hex(16), "eph": b64(spki(eph)), **(extra or {})}
        if test:
            r["test"] = True
        B = json.dumps(r).encode()
        sig = sign(signer, B)
        if tamper:
            B = B.replace(b"P2 gate", b"P2 GATE")
        call(a.server, "api/approvals", {"b": b64(B), "sig": sig})
        if tamper or (expires and expires < time.time() * 1000):  # perch would not serve these as open: lie
            f = home / "approvals" / f"{rid}.json"
            d = json.loads(f.read_text())
            d.update({"b": b64(B), "state": "open"})
            d["expires"] = now + 3600_000
            f.write_text(json.dumps(d))
        return rid, B, eph

    def opened(ans, B, eph):
        """The value in a signed approve answer, or None."""
        if not ans:
            return None
        A = unb64(ans["a"])
        answer_key.verify(unb64(ans["sig"]), A, ec.ECDSA(hashes.SHA256()))
        A = json.loads(A)
        if A.get("decision") != "approve" or unb64(A["bh"]) != sha(B):
            return None
        z = eph.exchange(ec.ECDH(), serialization.load_der_public_key(unb64(A["eph"])))
        key = HKDF(hashes.SHA256(), 32, salt=None, info=b"perch-approval v1" + sha(B)).derive(z)
        return AESGCM(key).decrypt(unb64(A["nonce"]), unb64(A["ct"]), sha(B)).decode()

    def open_in_app(rid, finger=False):
        """Opens rid like the Approve button; returns (message, prompt shown, answer)."""
        adb("logcat", "-c")
        adb("shell", "am", "start", "-n", "org.agentperch.app/.MainActivity", "--es", "approve", rid)
        prompt, msg = False, ""
        for _ in range(30):
            time.sleep(0.5)
            if "BiometricPrompt" in adb("shell", "dumpsys", "window", "|", "grep", "mCurrentFocus"):
                prompt = True
                if finger:
                    for _ in range(2):
                        adb("emu", "finger", "touch", "1"); time.sleep(1); adb("emu", "finger", "remove", "1"); time.sleep(1.5)
                        if "BiometricPrompt" not in adb("shell", "dumpsys", "window", "|", "grep", "mCurrentFocus"):
                            break
                else:
                    adb("shell", "input", "keyevent", "4")
            line = [l for l in adb("logcat", "-d", "-s", "perch:I").splitlines() if f"approval {rid}:" in l]
            if line:
                msg = line[-1].split(f"approval {rid}: ", 1)[1]
                break
        st = call(a.server, f"api/approvals/{rid}")
        return msg, prompt, st.get("answer")

    put_blobs({ENTRY: blob(), "Refusals/other-entry": blob(path="Refusals/elsewhere"),
               "Refusals/other-phone": blob(path="Refusals/other-phone", phone_code="0000-0000-0000"),
               "Refusals/expired": blob(path="Refusals/expired", expires=now - 1000), "Refusals/planted": blob(path="Refusals/planted", signer=other),
               "Refusals/wrong-aad": blob(path="Refusals/wrong-aad", aad_h=b"another header")})

    cases = [  # (name, request kwargs, expected words in the refusal)
        ("tampered request bytes", {"tamper": True}, "not signed by the approval daemon"),
        ("unknown host", {"host": "elsewhere"}, "no approval daemon key known"),
        ("signed by an unknown key", {"signer": other}, "not signed by the approval daemon"),
        ("expired request (relay says open)", {"expires": now - 1000}, "expired"),
        ("unknown kind", {"kind": "export-all"}, "unknown kind"),
        ("the old single-value kind", {"kind": "release"}, "unknown kind"),
        ("lease longer than 12 h", {"extra": {"lease_ms": 13 * 3600_000}}, "at most 12 h"),
        ("lease without a length", {"extra": {"lease_ms": 0}}, "at most 12 h"),
        ("blob for another entry", {"entry": "Refusals/other-entry"}, "another entry"),
        ("blob for another phone key", {"entry": "Refusals/other-phone"}, "another phone"),
        ("expired blob", {"entry": "Refusals/expired"}, "blob expired"),
        ("planted blob (not the laptop's)", {"entry": "Refusals/planted"}, "not signed by the laptop"),
        ("entry with no blob", {"entry": "Refusals/missing"}, "not on the phone yet"),
        ("test request carrying a real blob", {"test": True, "extra": {"blob": blob()}}, "test blob"),
        ("desktop unlock with another entry", {"kind": "desktop-unlock", "entry": "Refusals/other-entry"}, "login entry the laptop named"),
        ("desktop unlock for another host", {"kind": "desktop-unlock", "host": "elsewhere"}, "login entry the laptop named"),
    ]
    fails = 0
    for name, kw, want in cases:
        rid, _, _ = request(**kw)
        msg, prompt, ans = open_in_app(rid)
        ok = msg.startswith("Cannot be approved") and want in msg and not prompt and not ans
        fails += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {name}: {msg or '(no message)'}{'  [prompt shown]' if prompt else ''}{'  [answered]' if ans else ''}")
        call(a.server, f"api/approvals/{rid}/withdraw", {})

    # Wrong AAD: the blob verifies, the fingerprint opens the key, the payload does not decrypt.
    rid, _, _ = request(entry="Refusals/wrong-aad")
    msg, prompt, ans = open_in_app(rid, finger=True)
    ok = prompt and not ans and msg and not msg.startswith("Released")
    fails += not ok
    print(f"{'ok  ' if ok else 'FAIL'} blob with a wrong AAD (after the fingerprint): {msg or '(no message)'}{'  [answered]' if ans else ''}")
    call(a.server, f"api/approvals/{rid}/withdraw", {})

    # A desktop unlock for the named login entry opens ("Unlock laptop") and its value comes back.
    rid, B, eph = request(kind="desktop-unlock")
    adb("logcat", "-c")
    msg, prompt, ans = open_in_app(rid, finger=True)
    ok = prompt and ans and "laptop unlocks itself" in msg and opened(ans, B, eph) == value
    fails += not ok
    print(f"{'ok  ' if ok else 'FAIL'} desktop unlock for the login entry: only the login password goes ({msg})")

    # A good request opens, and its value comes back; then the same bytes reopened (replay).
    rid, B, eph = request()
    msg, prompt, ans = open_in_app(rid, finger=True)
    got = opened(ans, B, eph)
    ok = prompt and got and json.loads(got) == {"password": value, "otp": OTP} and "until done" in msg
    fails += not ok
    print(f"{'ok  ' if ok else 'FAIL'} valid lease: prompt, the whole entry back intact for the daemon ({msg})")
    f = home / "approvals" / f"{rid}.json"
    d = json.loads(f.read_text())
    d["state"] = "open"
    d.pop("answer", None)
    d.pop("ended", None)
    f.write_text(json.dumps(d))
    msg, prompt, ans2 = open_in_app(rid)
    ok = "already answered" in msg and not prompt
    fails += not ok
    print(f"{'ok  ' if ok else 'FAIL'} replayed request (relay reopens it): {msg or '(no message)'}")
    call(a.server, f"api/approvals/{rid}/withdraw", {})
    print("all refused as they should" if not fails else f"{fails} FAILED")
    sys.exit(1 if fails else 0)


main()

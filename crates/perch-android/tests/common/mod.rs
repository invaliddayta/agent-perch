//! Test fixtures: a fake (and when asked, lying) perch relay on 127.0.0.1:0, a fake shim Host,
//! and a fake Keystore that plays the phone's two hardware keys.
#![allow(dead_code)]

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{DerSignature, SigningKey};
use p256::elliptic_curve::Generate as _;
use p256::pkcs8::EncodePublicKey;
use perch_android::http::Http;
use perch_android::util::{b64, phone_code, sha256, unb64};
use perch_android::{Config, Engine, Host};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

pub fn spki(k: &SigningKey) -> Vec<u8> {
    p256::PublicKey::from(k.verifying_key())
        .to_public_key_der()
        .unwrap()
        .as_bytes()
        .to_vec()
}

pub fn sign(k: &SigningKey, m: &[u8]) -> String {
    let s: DerSignature = k.sign(m);
    b64(s.as_bytes())
}

/// One recorded request to the relay.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl Seen {
    pub fn header(&self, n: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| v.as_str())
    }
}

/// What `/api/push` serves on each connection, in order (the last repeats).
pub type PushScript = Vec<String>;

#[derive(Default)]
pub struct RelayState {
    pub trust: Option<Value>,
    pub blobs: HashMap<String, Value>,
    pub approvals: HashMap<String, Value>,
    pub seen: Vec<Seen>,
    pub push: PushScript,
    pub push_conns: usize,
    pub version: Option<Value>,
    pub apk: Vec<u8>,
    pub phone: Option<Value>,
}

pub struct Relay {
    pub url: String,
    pub st: Arc<Mutex<RelayState>>,
}

fn respond(s: &mut TcpStream, status: u16, body: &Value) {
    let b = body.to_string();
    let _ = write!(
        s,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}",
        b.len()
    );
}

impl Relay {
    pub fn start() -> Relay {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/", l.local_addr().unwrap().port());
        let st = Arc::new(Mutex::new(RelayState::default()));
        let st2 = st.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { continue };
                let st = st2.clone();
                std::thread::spawn(move || serve(c, st));
            }
        });
        Relay { url, st }
    }

    pub fn seen(&self, path_prefix: &str) -> Vec<Seen> {
        self.st
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|s| s.path.starts_with(path_prefix))
            .cloned()
            .collect()
    }

    /// Waits (≤ 5 s) until a request to `path_prefix` arrived.
    pub fn wait_seen(&self, path_prefix: &str, n: usize) -> Vec<Seen> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let s = self.seen(path_prefix);
            if s.len() >= n || Instant::now() > end {
                return s;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn approval(&self, id: &str) -> Value {
        self.st
            .lock()
            .unwrap()
            .approvals
            .get(id)
            .cloned()
            .unwrap_or(Value::Null)
    }
}

fn serve(mut c: TcpStream, st: Arc<Mutex<RelayState>>) {
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut line = String::new();
    if r.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').unwrap();
        if k.eq_ignore_ascii_case("content-length") {
            len = v.trim().parse().unwrap();
        }
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let path = path.trim_start_matches('/').to_string();
    st.lock().unwrap().seen.push(Seen {
        method: method.clone(),
        path: target.trim_start_matches('/').to_string(),
        headers,
        body: body.clone(),
    });

    let mut s = st.lock().unwrap();
    match (method.as_str(), path.as_str()) {
        ("GET", "api/vault/trust") => match &s.trust {
            Some(t) => respond(&mut c, 200, t),
            None => respond(&mut c, 404, &json!({"error": "not enrolled yet"})),
        },
        ("GET", "api/vault/blob") => {
            let p = query.strip_prefix("path=").unwrap_or("");
            let p = urldecode(p);
            match s.blobs.get(&p) {
                Some(b) => respond(&mut c, 200, b),
                None => respond(
                    &mut c,
                    404,
                    &json!({"error": "no blob for this entry (export at the laptop)"}),
                ),
            }
        }
        ("POST", "api/vault/phone") => {
            s.phone = Some(body);
            respond(&mut c, 200, &json!({"ok": true}));
        }
        ("GET", "api/approvals") => {
            let mut a: Vec<Value> = s
                .approvals
                .values()
                .filter(|a| a["state"] == "open")
                .cloned()
                .collect();
            a.sort_by_key(|x| x["id"].as_str().unwrap_or("").to_string());
            respond(&mut c, 200, &json!({"approvals": a}));
        }
        ("POST", "api/app/install") => respond(&mut c, 200, &json!({"ok": true})),
        ("GET", "app/version") => match &s.version {
            Some(v) => respond(&mut c, 200, v),
            None => respond(&mut c, 404, &json!({"error": "no build"})),
        },
        ("GET", "app/perch.apk") => {
            let apk = s.apk.clone();
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\ncontent-type: application/vnd.android.package-archive\r\ncontent-length: {}\r\n\r\n",
                apk.len()
            );
            let _ = c.write_all(&apk);
        }
        ("GET", "api/push") => {
            let n = s.push_conns;
            s.push_conns += 1;
            let script = s.push.get(n).or(s.push.last()).cloned().unwrap_or_default();
            drop(s);
            // Chunked like axum's SSE responses; one chunk per event, then the end.
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"
            );
            for part in script.split_inclusive("\n\n") {
                let _ = write!(c, "{:x}\r\n{part}\r\n", part.len());
                let _ = c.flush();
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = write!(c, "0\r\n\r\n");
        }
        _ => {
            if let Some(rest) = path.strip_prefix("api/approvals/") {
                let mut it = rest.splitn(2, '/');
                let id = it.next().unwrap().to_string();
                let action = it.next();
                let Some(ap) = s.approvals.get_mut(&id) else {
                    respond(&mut c, 404, &json!({"error": "no such request"}));
                    return;
                };
                match (method.as_str(), action) {
                    ("GET", None) => {
                        let v = ap.clone();
                        respond(&mut c, 200, &v);
                    }
                    ("POST", Some("answer")) => {
                        if ap["state"] != "open" {
                            respond(&mut c, 409, &json!({"error": "already ended"}));
                            return;
                        }
                        ap["answer"] = body.clone();
                        ap["state"] = "approved".into(); // the fake does not decode A
                        respond(&mut c, 200, &json!({"ok": true}));
                    }
                    ("POST", Some("notified")) => respond(&mut c, 200, &json!({"ok": true})),
                    _ => respond(&mut c, 404, &json!({"error": "not found"})),
                }
            } else {
                respond(&mut c, 404, &json!({"error": "not found"}));
            }
        }
    }
}

fn urldecode(s: &str) -> String {
    let b = s.as_bytes();
    let mut o = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => o.push(b' '),
            b'%' if i + 2 < b.len() => {
                o.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 2;
            }
            c => o.push(c),
        }
        i += 1;
    }
    String::from_utf8(o).unwrap()
}

/// The shim, faked: records what the engine asked of Android.
#[derive(Default)]
pub struct FakeHost {
    pub calls: Mutex<Vec<(String, Value)>>,
    pub can_install: Mutex<bool>,
    pub notifications_enabled: bool,
}

impl FakeHost {
    pub fn ops(&self, op: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _)| o == op)
            .map(|(_, v)| v.clone())
            .collect()
    }
    pub fn wait_op(&self, op: &str, n: usize) -> Vec<Value> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let v = self.ops(op);
            if v.len() >= n || Instant::now() > end {
                return v;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Host for FakeHost {
    fn call(&self, op: &str, arg: &Value) -> Value {
        self.calls
            .lock()
            .unwrap()
            .push((op.to_string(), arg.clone()));
        match op {
            "notify" => json!({"enabled": self.notifications_enabled}),
            "timeShort" => json!({"text": "10:42"}),
            "canInstall" => json!({"ok": *self.can_install.lock().unwrap()}),
            "install" => {
                let p = arg["path"].as_str().unwrap();
                assert!(std::path::Path::new(p).exists());
                json!({})
            }
            _ => Value::Null,
        }
    }
}

/// The phone's hardware keys, faked: `vault` is an opaque RSA stand-in (the test maps each wk to
/// the AES key it wraps, as the Keystore's OAEP unwrap would), `answer` a real P-256 key.
pub struct Keystore {
    pub vault_spki: Vec<u8>,
    pub answer: SigningKey,
    pub wrapped: Mutex<HashMap<Vec<u8>, [u8; 32]>>,
}

impl Keystore {
    pub fn new() -> Keystore {
        let mut v = vec![0x30, 0x82];
        v.extend_from_slice(&perch_android::util::random_bytes::<64>());
        Keystore {
            vault_spki: v,
            answer: SigningKey::generate(),
            wrapped: Mutex::new(HashMap::new()),
        }
    }
    pub fn answer_spki(&self) -> Vec<u8> {
        spki(&self.answer)
    }
    pub fn code(&self) -> String {
        phone_code(&self.vault_spki, &self.answer_spki())
    }
    /// The laptop's RSA-OAEP seal to the vault key, faked.
    pub fn wrap(&self, k: [u8; 32]) -> Vec<u8> {
        let wk = perch_android::util::random_bytes::<256>().to_vec();
        self.wrapped.lock().unwrap().insert(wk.clone(), k);
        wk
    }
    pub fn unwrap(&self, wk_b64: &str) -> Vec<u8> {
        self.wrapped
            .lock()
            .unwrap()
            .get(&unb64(wk_b64).unwrap())
            .expect("wk the vault key never wrapped")
            .to_vec()
    }
    pub fn keys_json(&self) -> Value {
        json!({"vault": b64(&self.vault_spki), "answer": b64(&self.answer_spki())})
    }
}

pub fn engine_with(
    relay: &Relay,
    host: Arc<FakeHost>,
    dir: &std::path::Path,
    version: i64,
) -> Arc<Engine> {
    let cfg = Config {
        files_dir: dir.join("files"),
        cache_dir: dir.join("cache"),
        default_server: relay.url.clone(),
        version_code: version,
        version_name: format!("0.{version} (abc1234)"),
        device: "Pixel 9 Pro, Android 16".into(),
    };
    std::fs::create_dir_all(&cfg.files_dir).unwrap();
    std::fs::create_dir_all(&cfg.cache_dir).unwrap();
    Engine::new(
        cfg,
        None,
        host,
        Http::default(),
        perch_android::engine::system_clock(),
    )
}

/// The outcome of opening a request like the Approve button does.
#[derive(Debug, Default)]
pub struct Opened {
    pub msg: String,
    pub prompt: Option<Value>,
}

/// Approve `rid` through the engine as the shim would; `finger` = the user touches the sensor.
pub fn open_in_app(e: &Arc<Engine>, ks: &Keystore, rid: &str, finger: bool) -> Opened {
    let r = e.call("approveStart", &json!({"id": rid}));
    let Some(p) = r.get("prompt").cloned() else {
        return Opened {
            msg: r["say"].as_str().unwrap_or("").to_string(),
            prompt: None,
        };
    };
    let token = p["token"].as_str().unwrap().to_string();
    if !finger {
        e.call("approveEnd", &json!({"token": token}));
        return Opened {
            msg: String::new(),
            prompt: Some(p),
        };
    }
    let mut k = ks.unwrap(p["wk"].as_str().unwrap());
    let r = e.approve_unlocked(&token, &mut k);
    assert!(k.iter().all(|b| *b == 0), "the unwrapped key is wiped");
    if let Some(say) = r.get("say") {
        return Opened {
            msg: say.as_str().unwrap().to_string(),
            prompt: Some(p),
        };
    }
    let a = unb64(r["sign"].as_str().unwrap()).unwrap();
    let sig = sign(&ks.answer, &a);
    let r = e.call("answerSigned", &json!({"token": token, "sig": sig}));
    Opened {
        msg: r["say"].as_str().unwrap().to_string(),
        prompt: Some(p),
    }
}

pub fn sha(b: &[u8]) -> [u8; 32] {
    sha256(b)
}

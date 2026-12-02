//! Test harness: a server on 127.0.0.1:0 with a temp PERCH_HOME, a fixture dist, no background
//! work, offline usage, no tailscale; a unique PERCH_TMUX_SOCKET per test process.
#![allow(dead_code)]

use perch_web::{start, Running, ServerConfig, TlsOptions, WebOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

static ENV: Once = Once::new();

/// Must run before any thread reads the environment (every test calls it first).
pub fn isolate() -> String {
    let sock = format!("perch-test-{}-0", std::process::id());
    let s2 = sock.clone();
    ENV.call_once(move || unsafe {
        std::env::set_var("PERCH_TMUX_SOCKET", &s2);
        std::env::set_var("PI_CODING_AGENT_DIR", "/nonexistent-perch-test");
    });
    sock
}

pub struct Srv {
    pub dir: tempfile::TempDir,
    pub home: PathBuf,
    pub addr: SocketAddr,
    pub running: Option<Running>,
}

impl Srv {
    pub fn url(&self, p: &str) -> String {
        format!("http://{}{p}", self.addr)
    }
    pub async fn stop(mut self) {
        if let Some(r) = self.running.take() {
            r.shutdown().await;
        }
    }
}

pub fn write(p: &Path, s: impl AsRef<[u8]>) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

pub fn make_dist(dir: &Path) -> PathBuf {
    let d = dir.join("dist");
    write(&d.join("index.html"), "<!doctype html><title>perch</title>");
    write(&d.join("assets/main-1a2b3c4d.js"), "console.log(1)");
    // A precompressed sibling, as scripts/build-web.sh writes them (served on Accept-Encoding: gzip).
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    std::io::Write::write_all(&mut gz, b"console.log(1)").unwrap();
    write(&d.join("assets/main-1a2b3c4d.js.gz"), gz.finish().unwrap());
    write(&d.join("assets/perch_ui_bg.0123abcd.wasm"), b"\0asm\x01\0\0\0");
    write(&d.join("assets/style.css"), "body{}");
    write(&d.join("fonts/a.woff2"), "font");
    write(&d.join("sw.js"), "self.x=1");
    write(&d.join("manifest.webmanifest"), "{}");
    write(&d.join("icon-192.png"), "png");
    write(&d.join("pcm-worklet.js"), "registerProcessor");
    d
}

pub fn config(home: &Path) -> ServerConfig {
    let mut c = ServerConfig::from_env(home);
    c.public_url = None;
    c.tls_domain = Some("perch-test.example.ts.net".into());
    c.tls_fetch = false;
    c.version = Some("test".into());
    c.stt_cmd = vec!["/nonexistent-stt".into()];
    c.push_heartbeat = Duration::from_secs(120);
    c.subagent_runs = home.join("runs");
    c.job_state = home.join("jobs");
    c.job_units = None;
    c.telemetry_dir = home.join("telemetry");
    c.background = false;
    c.usage_offline = true;
    c
}

pub fn seed_home(home: &Path) {
    std::fs::create_dir_all(home).unwrap();
    write(&home.join("settings.json"), r#"{"workerModels":[{"model":"anthropic/claude","thinking":"high"}],"userName":"Tester"}"#);
    write(
        &home.join("models.json"),
        r#"{"updated":1,"models":[{"id":"anthropic/claude","provider":"anthropic","name":"claude","reasoning":true,"thinking":["off","high"]}]}"#,
    );
}

pub async fn serve_with(f: impl FnOnce(&Path, &mut ServerConfig, &mut WebOptions)) -> Srv {
    isolate();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    seed_home(&home);
    let dist = make_dist(dir.path());
    let mut cfg = config(&home);
    let mut opts = WebOptions { home: home.clone(), dist, listen: vec!["127.0.0.1:0".parse().unwrap()], tls: None, hostnames: vec!["perch.example".into()] };
    f(dir.path(), &mut cfg, &mut opts);
    let running = start(opts, cfg).await.unwrap();
    let addr = running.addrs[0];
    Srv { dir, home, addr, running: Some(running) }
}

pub async fn serve() -> Srv {
    serve_with(|_, _, _| {}).await
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
}

/// A raw HTTP/1.1 exchange (for things reqwest normalises away: bad Host, raw paths).
pub fn raw(addr: SocketAddr, req: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

// ------------------------------------------------------------------ minimal websocket client

pub struct Ws {
    s: TcpStream,
    buf: Vec<u8>,
}

pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
    Close(u16),
}

impl Ws {
    /// Upgrade; `Err(response head)` when the server did not switch protocols.
    pub fn connect(addr: SocketAddr, path: &str, origin: Option<&str>) -> Result<Ws, String> {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let origin = origin.map(|o| format!("Origin: {o}\r\n")).unwrap_or_default();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{origin}\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut b).unwrap_or(0) == 0 {
                break;
            }
            head.push(b[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        if !head.starts_with("HTTP/1.1 101") {
            // keep-alive: the body is small and arrives at once
            s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let mut rest = Vec::new();
            let _ = s.read_to_end(&mut rest);
            return Err(format!("{head}{}", String::from_utf8_lossy(&rest)));
        }
        Ok(Ws { s, buf: Vec::new() })
    }

    fn send(&mut self, op: u8, data: &[u8]) {
        let mut f = vec![0x80 | op];
        let n = data.len();
        if n < 126 {
            f.push(0x80 | n as u8);
        } else if n < 65536 {
            f.push(0x80 | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            f.push(0x80 | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
        let mask = [1u8, 2, 3, 4];
        f.extend_from_slice(&mask);
        f.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        let _ = self.s.write_all(&f);
    }
    pub fn text(&mut self, t: &str) {
        self.send(1, t.as_bytes());
    }
    pub fn binary(&mut self, d: &[u8]) {
        self.send(2, d);
    }
    /// A clean close (code 1000), as a browser's `ws.close()`.
    pub fn close(&mut self) {
        self.send(8, &1000u16.to_be_bytes());
    }

    fn fill(&mut self, n: usize) -> bool {
        let mut b = [0u8; 65536];
        while self.buf.len() < n {
            match self.s.read(&mut b) {
                Ok(0) | Err(_) => return false,
                Ok(k) => self.buf.extend_from_slice(&b[..k]),
            }
        }
        true
    }

    /// The next data or close frame (pings answered), `None` when the connection ended.
    pub fn next(&mut self) -> Option<Frame> {
        loop {
            if !self.fill(2) {
                return None;
            }
            let op = self.buf[0] & 0x0f;
            let mut len = (self.buf[1] & 0x7f) as usize;
            let mut off = 2;
            if len == 126 {
                self.fill(4);
                len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                off = 4;
            } else if len == 127 {
                self.fill(10);
                len = u64::from_be_bytes(self.buf[2..10].try_into().unwrap()) as usize;
                off = 10;
            }
            if !self.fill(off + len) {
                return None;
            }
            let data: Vec<u8> = self.buf[off..off + len].to_vec();
            self.buf.drain(..off + len);
            match op {
                1 => return Some(Frame::Text(String::from_utf8_lossy(&data).into_owned())),
                2 => return Some(Frame::Binary(data)),
                8 => return Some(Frame::Close(if data.len() >= 2 { u16::from_be_bytes([data[0], data[1]]) } else { 1005 })),
                9 => self.send(10, &data),
                _ => {}
            }
        }
    }

    /// Next text frame parsed as JSON (skipping binary frames).
    pub fn next_json(&mut self) -> Option<serde_json::Value> {
        loop {
            match self.next()? {
                Frame::Text(t) => return serde_json::from_str(&t).ok(),
                Frame::Binary(_) => continue,
                Frame::Close(_) => return None,
            }
        }
    }
}

/// A self-signed certificate for `name` via the openssl CLI (None if openssl is missing).
pub fn self_signed(dir: &Path, name: &str, days: u32) -> Option<(PathBuf, PathBuf)> {
    let crt = dir.join(format!("{name}.crt"));
    let key = dir.join(format!("{name}.key"));
    let ok = std::process::Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-subj"])
        .arg(format!("/CN={name}"))
        .args(["-addext"])
        .arg(format!("subjectAltName=DNS:{name}"))
        .args(["-days", &days.to_string(), "-keyout"])
        .arg(&key)
        .arg("-out")
        .arg(&crt)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?
        .success();
    ok.then_some((crt, key))
}

pub fn tls_opts(crt: PathBuf, key: PathBuf) -> TlsOptions {
    TlsOptions { listen: "127.0.0.1:0".parse().unwrap(), cert: crt, key }
}

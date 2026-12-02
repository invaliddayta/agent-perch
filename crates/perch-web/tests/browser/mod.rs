//! Shared harness for the browser suites (`tests/browser_*.rs`): the real Rust server
//! (in-process, `127.0.0.1:0`, temp `PERCH_HOME`, own tmux socket) serving the real WASM dist from
//! `target/web-dist`, driven by headless Chromium through the `agent-browser` CLI, as the TS
//! baseline's browser tests did. Every test skips (passes with a note) without `agent-browser`.
//!
//! Cleanup on every exit path: [`Browser`] closes its session and removes its short `/tmp` dir in
//! `Drop`; [`Server`] shuts the server down in `Drop`; both run during a panic's unwind.
#![allow(dead_code)]

use base64::Engine as _;
use perch_web::{start, Running, ServerConfig, WebOptions};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

static ENV: Once = Once::new();
static SEQ: AtomicUsize = AtomicUsize::new(0);

/// Process-wide isolation; must run before the first thread reads the environment.
/// `extra` env pairs are set once too (only the first caller's take effect).
pub fn isolate(extra: &[(&str, &str)]) -> String {
    let sock = format!("perch-test-{}-0", std::process::id());
    let s2 = sock.clone();
    let extra: Vec<(String, String)> = extra.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    ENV.call_once(move || unsafe {
        std::env::set_var("PERCH_TMUX_SOCKET", &s2);
        if std::env::var_os("PI_CODING_AGENT_DIR").is_none() {
            std::env::set_var("PI_CODING_AGENT_DIR", "/nonexistent-perch-test");
        }
        for (k, v) in extra {
            std::env::set_var(k, v);
        }
    });
    sock
}

/// `agent-browser` on PATH. Browser tests are `#[ignore]`d; when run without it they skip.
pub fn have_browser() -> bool {
    Command::new("agent-browser").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

#[macro_export]
macro_rules! need_browser {
    () => {
        if !browser::have_browser() {
            eprintln!("SKIP: needs agent-browser (headless Chrome)");
            return;
        }
    };
}

/// The prebuilt dist (`PERCH_WEB_DIST`, else `<workspace>/target/web-dist`). Never built here.
pub fn dist() -> PathBuf {
    let d = std::env::var_os("PERCH_WEB_DIST")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/web-dist"));
    let d = std::fs::canonicalize(&d).unwrap_or(d);
    assert!(
        d.join("index.html").is_file() && d.join("sw.js").is_file(),
        "browser tests need the web dist at {}: build it first with `nix develop --no-write-lock-file -c scripts/build-web.sh`",
        d.display()
    );
    d
}

/// The asset in `dist/assets` whose name starts with `prefix-` and ends with `ext`.
pub fn asset(dist: &Path, prefix: &str, ext: &str) -> String {
    std::fs::read_dir(dist.join("assets"))
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .find(|n| n.starts_with(&format!("{prefix}-")) && n.ends_with(ext))
        .unwrap_or_else(|| panic!("no {prefix}-*{ext} in the dist"))
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_default()
}

/// A short temp dir under /tmp (Chromium's Unix socket below TMPDIR must stay < 108 bytes).
pub fn short_tmp(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(&format!("pg-{tag}-")).tempdir_in("/tmp").unwrap()
}

pub fn write(p: &Path, s: impl AsRef<[u8]>) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

/// settings.json and the boss's models.json, so the server never asks the real `pi --list-models`.
pub fn seed_home(home: &Path) {
    std::fs::create_dir_all(home).unwrap();
    write(&home.join("settings.json"), r#"{"workerModels":[{"model":"anthropic/claude","thinking":"high"}],"userName":"Tester"}"#);
    write(
        &home.join("models.json"),
        r#"{"updated":1,"models":[{"id":"anthropic/claude","provider":"anthropic","name":"claude","reasoning":true,"thinking":["off","high"]},{"id":"openai/gpt","provider":"openai","name":"gpt","reasoning":false,"thinking":["off"]}]}"#,
    );
}

/// A worker's `status.json`, as the TS fixtures wrote it (pid: this test process, so it is alive).
pub fn worker(home: &Path, name: &str, state: &str, headline: &str) {
    let ts = now_ms();
    let role = if name == "boss" { "boss" } else { "worker" };
    write(
        &home.join("agents").join(name).join("status.json"),
        serde_json::json!({
            "name": name, "role": role, "state": state, "headline": headline, "milestones": ["Synthetic milestone"],
            "completed": 0, "started": ts, "updated": ts, "heartbeat": ts, "pid": std::process::id(), "cost": 0, "tokens": 0,
            "activity": [], "activityAt": ts, "pending": [], "tmux": name,
        })
        .to_string(),
    );
}

/// tmux sessions on this test's own socket (`perch-test-<pid>-0`), killed with the server.
pub struct Tmux(pub String);

impl Tmux {
    pub fn new(sock: &str, sessions: &[&str]) -> Tmux {
        assert!(sock.starts_with("perch-test-"), "never a shared tmux socket");
        let t = Tmux(sock.to_string());
        for s in sessions {
            t.session(s);
        }
        t
    }
    pub fn session(&self, name: &str) {
        let ok = Command::new("tmux")
            .args(["-L", &self.0, "-f", "/dev/null", "new-session", "-d", "-s", name, "-x", "80", "-y", "24", "sh"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "tmux new-session {name}");
    }
}

impl Drop for Tmux {
    fn drop(&mut self) {
        // Our own per-process socket: never a shared one.
        let _ = Command::new("tmux").args(["-L", &self.0, "kill-server"]).stderr(Stdio::null()).status();
        let uid = unsafe { libc::getuid() };
        let dir = std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into());
        let _ = std::fs::remove_file(format!("{dir}/tmux-{uid}/{}", self.0));
    }
}

// ------------------------------------------------------------------------------------ server

pub struct Server {
    pub rt: tokio::runtime::Runtime,
    running: Option<Running>,
    pub addr: SocketAddr,
    pub home: PathBuf,
    pub dist: PathBuf,
}

/// The test config: no TLS, no tailscale, offline usage, no background work (callers flip what
/// their suite needs).
pub fn config(home: &Path) -> ServerConfig {
    let mut c = ServerConfig::from_env(home);
    c.public_url = None;
    c.tls_domain = None;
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

impl Server {
    /// Start on `127.0.0.1:port` (0: kernel's choice) with `cfg` serving `dist`.
    pub fn start(home: &Path, dist: &Path, port: u16, cfg: ServerConfig) -> Server {
        if !home.join("models.json").exists() {
            seed_home(home);
        }
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
        let opts = WebOptions {
            home: home.to_path_buf(),
            dist: dist.to_path_buf(),
            listen: vec![SocketAddr::from(([127, 0, 0, 1], port))],
            tls: None,
            hostnames: vec![],
        };
        // A port just freed by a previous server may linger briefly.
        let t = Instant::now();
        let running = loop {
            match rt.block_on(start(opts.clone(), cfg.clone())) {
                Ok(r) => break r,
                Err(e) if t.elapsed() < Duration::from_secs(10) && port != 0 => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => panic!("perch web did not start: {e}"),
            }
        };
        let addr = running.addrs[0];
        Server { rt, running: Some(running), addr, home: home.to_path_buf(), dist: dist.to_path_buf() }
    }
    pub fn url(&self, p: &str) -> String {
        format!("http://{}{p}", self.addr)
    }
    pub fn stop(&mut self) {
        if let Some(r) = self.running.take() {
            self.rt.block_on(r.shutdown());
        }
    }
    /// `GET path` (status, lowercase headers, body).
    pub fn get(&self, path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
        http(self.addr, "GET", path, &[], b"")
    }
    pub fn state(&self) -> Value {
        let (st, _, b) = self.get("/api/state");
        assert_eq!(st, 200);
        serde_json::from_slice(&b).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One HTTP/1.1 exchange with `Connection: close` (enough for the few direct checks).
pub fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").expect("no HTTP head");
    let head = String::from_utf8_lossy(&out[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let hs: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())))
        .collect();
    let mut body = out[split + 4..].to_vec();
    if hs.iter().any(|(k, v)| k == "transfer-encoding" && v.contains("chunked")) {
        body = dechunk(&body);
    }
    (status, hs, body)
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(nl) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(String::from_utf8_lossy(&b[..nl]).split(';').next().unwrap().trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.extend_from_slice(&b[nl + 2..nl + 2 + n]);
        b = &b[nl + 2 + n + 2..];
    }
    out
}

pub fn header<'a>(hs: &'a [(String, String)], k: &str) -> &'a str {
    hs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or("")
}

/// A port nobody listens on right now (for restarting a server on the same address).
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

// ----------------------------------------------------------------------------------- browser

pub struct Browser {
    pub session: String,
    tmp: tempfile::TempDir,
    args: String,
    init: Option<PathBuf>,
    pub timeout: Duration,
}

impl Browser {
    /// A fresh headless session `pg-<tag>-<pid>-<n>`; `args` become `AGENT_BROWSER_ARGS`.
    pub fn new(tag: &str, args: &[&str]) -> Browser {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        Browser {
            session: format!("pg-{tag}-{}-{n}", std::process::id()),
            tmp: short_tmp(tag),
            args: args.join(","),
            init: None,
            timeout: Duration::from_secs(60),
        }
    }
    /// A page init script (runs before the page's own scripts), registered at browser launch:
    /// call before the first command.
    pub fn init_script(&mut self, path: &Path) {
        self.init = Some(path.to_path_buf());
    }
    pub fn tmp(&self) -> &Path {
        self.tmp.path()
    }

    pub fn try_ab(&self, args: &[&str]) -> Result<String, String> {
        run_timeout(self.cmd(args), self.timeout)
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new("agent-browser");
        c.arg("--session").arg(&self.session).args(args).env("TMPDIR", self.tmp.path());
        c.env_remove("AGENT_BROWSER_SESSION");
        match &self.init {
            Some(p) => c.env("AGENT_BROWSER_INIT_SCRIPTS", p),
            None => c.env_remove("AGENT_BROWSER_INIT_SCRIPTS"),
        };
        if self.args.is_empty() {
            c.env_remove("AGENT_BROWSER_ARGS");
        } else {
            c.env("AGENT_BROWSER_ARGS", &self.args);
        }
        c
    }
    pub fn ab(&self, args: &[&str]) -> String {
        self.try_ab(args).unwrap_or_else(|e| panic!("agent-browser {}: {e}\n{}", args.join(" "), self.diag()))
    }
    /// Evaluate JS (base64, so quoting never matters); the JSON result.
    pub fn js(&self, src: &str) -> Value {
        let b = base64::engine::general_purpose::STANDARD.encode(src);
        let out = self.ab(&["eval", "-b", &b]);
        serde_json::from_str(&out).unwrap_or(Value::String(out))
    }
    pub fn try_js(&self, src: &str) -> Result<Value, String> {
        let b = base64::engine::general_purpose::STANDARD.encode(src);
        let out = self.try_ab(&["eval", "-b", &b])?;
        Ok(serde_json::from_str(&out).unwrap_or(Value::String(out)))
    }
    pub fn js_bool(&self, src: &str) -> bool {
        self.js(src) == Value::Bool(true)
    }
    /// Wait (in the page) until `expr` is truthy.
    pub fn wait(&self, expr: &str) {
        self.wait_ms(expr, 30_000);
    }
    /// Wait until `sel` matches an element.
    pub fn wait_sel(&self, sel: &str) {
        self.wait(&format!("!!document.querySelector({})", js_str(sel)));
    }
    pub fn wait_ms(&self, expr: &str, ms: u64) {
        if let Err(e) = self.try_ab(&["wait", "--timeout", &ms.to_string(), "--fn", expr]) {
            panic!("waiting for `{expr}`: {e}\n{}", self.diag());
        }
    }
    /// Poll from the test side (for conditions that need a page reload or the server).
    pub fn until(&self, what: &str, secs: u64, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if f() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        panic!("timed out waiting for {what}\n{}", self.diag());
    }
    pub fn open(&self, url: &str) {
        self.ab(&["open", url]);
    }
    pub fn viewport(&self, w: u32, h: u32) {
        self.ab(&["set", "viewport", &w.to_string(), &h.to_string()]);
    }
    pub fn click(&self, sel: &str) {
        self.ab(&["click", sel]);
    }
    /// Scroll into view, then a real click.
    pub fn click_el(&self, sel: &str) {
        self.js(&format!("document.querySelector({})?.scrollIntoView({{block:'center'}}); true", js_str(sel)));
        self.ab(&["click", sel]);
    }
    /// Page errors (uncaught exceptions) since the last clear.
    pub fn page_errors(&self) -> Vec<String> {
        let out = self.try_ab(&["--json", "errors"]).unwrap_or_default();
        let v: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        let errs = v.pointer("/data/errors").and_then(Value::as_array).cloned().unwrap_or_default();
        errs.iter().map(|e| e["text"].as_str().unwrap_or_default().to_string()).collect()
    }
    /// Console messages at level error, from agent-browser's JSON console log.
    pub fn console_errors(&self) -> Vec<String> {
        let out = self.try_ab(&["--json", "console"]).unwrap_or_default();
        let v: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        let msgs = v.pointer("/data/messages").and_then(Value::as_array).cloned().unwrap_or_default();
        msgs.iter()
            .filter(|m| m["type"] == "error")
            .map(|m| m["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }
    pub fn clear_logs(&self) {
        let _ = self.try_ab(&["console", "--clear"]);
        let _ = self.try_ab(&["errors", "--clear"]);
    }
    /// What the page looked like, for failure messages.
    pub fn diag(&self) -> String {
        let url = self.try_ab(&["get", "url"]).unwrap_or_default();
        let errs = self.page_errors();
        let b = base64::engine::general_purpose::STANDARD.encode("document.body ? document.body.innerText.slice(0, 1500) : ''");
        let text = self.try_ab(&["eval", "-b", &b]).unwrap_or_default();
        format!("url: {url}\npage errors: {errs:?}\nconsole errors: {:?}\npage text: {text}", self.console_errors())
    }
    /// The DevTools endpoint (`ws://...`) of this session's browser.
    pub fn cdp_url(&self) -> String {
        self.ab(&["get", "cdp-url"])
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let mut c = self.cmd(&["close"]);
        let _ = run_timeout(std::mem::replace(&mut c, Command::new("true")), Duration::from_secs(15));
    }
}

/// Run with a deadline; kill on timeout. Ok(stdout) on exit 0, else Err(stderr or stdout).
pub fn run_timeout(mut c: Command, limit: Duration) -> Result<String, String> {
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| format!("spawn: {e}"))?;
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t1 = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = so.read_to_string(&mut s);
        s
    });
    let t2 = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = se.read_to_string(&mut s);
        s
    });
    let end = Instant::now() + limit;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(s);
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = t1.join().unwrap_or_default();
    let err = t2.join().unwrap_or_default();
    match status {
        Some(s) if s.success() => Ok(out.trim().to_string()),
        Some(s) => Err(format!("exit {s}: {}{}", err.trim(), if err.trim().is_empty() { out.trim() } else { "" })),
        None => Err(format!("timed out after {limit:?}: {}", err.trim())),
    }
}

/// A JS string literal.
pub fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

// ------------------------------------------------------------------------- CDP (raw input)

/// A minimal DevTools-protocol client over a WebSocket (ws:// on loopback), for input that
/// agent-browser has no command for (multitouch), as the TS test did with `/json/list`.
pub struct Cdp {
    s: TcpStream,
    buf: Vec<u8>,
    id: u64,
    session: Option<String>,
}

impl Cdp {
    /// Connect to the browser endpoint and attach to the first page target (flattened session).
    pub fn page(browser_ws: &str) -> Cdp {
        let rest = browser_ws.strip_prefix("ws://").expect("cdp url is ws://");
        let (hostport, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
        let mut s = TcpStream::connect(hostport).unwrap();
        // SwiftShader WebGL frames under heavy host load can stall the browser main thread >10s.
        s.set_read_timeout(Some(Duration::from_secs(45))).unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            assert!(s.read(&mut b).unwrap() == 1, "cdp handshake ended");
            head.push(b[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101"), "cdp handshake: {}", String::from_utf8_lossy(&head));
        let mut c = Cdp { s, buf: Vec::new(), id: 0, session: None };
        let targets = c.call("Target.getTargets", serde_json::json!({}));
        let page = targets["targetInfos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["type"] == "page")
            .expect("a page target")["targetId"]
            .clone();
        let r = c.call("Target.attachToTarget", serde_json::json!({"targetId": page, "flatten": true}));
        c.session = Some(r["sessionId"].as_str().unwrap().to_string());
        c
    }

    pub fn call(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        let mut msg = serde_json::json!({"id": id, "method": method, "params": params});
        if let Some(s) = &self.session {
            msg["sessionId"] = Value::String(s.clone());
        }
        self.send(msg.to_string().as_bytes());
        loop {
            let v: Value = serde_json::from_slice(&self.recv()).unwrap();
            if v["id"] == id {
                if let Some(e) = v.get("error") {
                    panic!("{method}: {e}");
                }
                return v["result"].clone();
            }
        }
    }

    fn send(&mut self, data: &[u8]) {
        let mut f = vec![0x81];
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
        let mask = [7u8, 1, 3, 9];
        f.extend_from_slice(&mask);
        f.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.s.write_all(&f).unwrap();
    }

    fn fill(&mut self, n: usize) {
        let mut b = [0u8; 65536];
        while self.buf.len() < n {
            match self.s.read(&mut b) {
                Ok(0) => panic!("cdp socket closed"),
                Ok(k) => self.buf.extend_from_slice(&b[..k]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("cdp read: {e:?}"),
            }
        }
    }

    /// The next complete text message (continuation frames joined).
    fn recv(&mut self) -> Vec<u8> {
        let mut msg = Vec::new();
        loop {
            self.fill(2);
            let fin = self.buf[0] & 0x80 != 0;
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
            self.fill(off + len);
            let data: Vec<u8> = self.buf[off..off + len].to_vec();
            self.buf.drain(..off + len);
            match op {
                0..=2 => {
                    msg.extend_from_slice(&data);
                    if fin {
                        return msg;
                    }
                }
                8 => panic!("cdp socket closed"),
                _ => {}
            }
        }
    }
}

/// Wait until a server-side condition holds (polling).
pub fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

// ------------------------------------------------------------------------------- GLB fixtures

/// Port of `test/glb-review.ts`'s `packGlb` / `boxGeom` / `buildMultiBoxGlb` and its CAD (Z-up,
/// mm, authored explode, XSS-test labels) and PCB (Y-up, m) fixtures.
pub mod glb {
    use serde_json::{json, Value};

    fn pad4(mut b: Vec<u8>, fill: u8) -> Vec<u8> {
        while !b.len().is_multiple_of(4) {
            b.push(fill);
        }
        b
    }

    pub fn pack(gltf: &Value, bin: &[u8]) -> Vec<u8> {
        let json_chunk = pad4(gltf.to_string().into_bytes(), 0x20);
        let mut body = Vec::new();
        body.extend_from_slice(&(json_chunk.len() as u32).to_le_bytes());
        body.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        body.extend_from_slice(&json_chunk);
        if !bin.is_empty() {
            let b = pad4(bin.to_vec(), 0);
            body.extend_from_slice(&(b.len() as u32).to_le_bytes());
            body.extend_from_slice(&0x004E_4942u32.to_le_bytes());
            body.extend_from_slice(&b);
        }
        let mut out = Vec::new();
        out.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(12 + body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    pub struct Box3 {
        pub name: &'static str,
        pub pos: [f64; 3],
        pub half: [f64; 3],
        pub color: [f64; 4],
        pub metallic: f64,
        pub roughness: f64,
        pub extras: Option<Value>,
    }

    fn geom(h: [f64; 3]) -> (Vec<f32>, Vec<f32>, Vec<u16>, [f64; 3], [f64; 3]) {
        type Face = ([f64; 3], [[f64; 3]; 4]);
        let faces: [Face; 6] = [
            ([0., 0., 1.], [[-1., -1., 1.], [1., -1., 1.], [1., 1., 1.], [-1., 1., 1.]]),
            ([0., 0., -1.], [[1., -1., -1.], [-1., -1., -1.], [-1., 1., -1.], [1., 1., -1.]]),
            ([1., 0., 0.], [[1., -1., 1.], [1., -1., -1.], [1., 1., -1.], [1., 1., 1.]]),
            ([-1., 0., 0.], [[-1., -1., -1.], [-1., -1., 1.], [-1., 1., 1.], [-1., 1., -1.]]),
            ([0., 1., 0.], [[-1., 1., 1.], [1., 1., 1.], [1., 1., -1.], [-1., 1., -1.]]),
            ([0., -1., 0.], [[-1., -1., -1.], [1., -1., -1.], [1., -1., 1.], [-1., -1., 1.]]),
        ];
        let (mut pos, mut nor, mut idx) = (Vec::new(), Vec::new(), Vec::new());
        let (mut min, mut max) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for (n, verts) in faces {
            let base = (pos.len() / 3) as u16;
            for v in verts {
                for k in 0..3 {
                    // f32 like the TS Float32Array, so min/max match the stored values exactly
                    let x = (v[k] * h[k]) as f32;
                    pos.push(x);
                    nor.push(n[k] as f32);
                    min[k] = min[k].min(x as f64);
                    max[k] = max[k].max(x as f64);
                }
            }
            idx.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        (pos, nor, idx, min, max)
    }

    pub fn multi_box(boxes: &[Box3], scene_extras: Option<Value>) -> Vec<u8> {
        let mut bin: Vec<u8> = Vec::new();
        let (mut views, mut accessors, mut materials, mut meshes, mut nodes) = (vec![], vec![], vec![], vec![], vec![]);
        let mut push = |bin: &mut Vec<u8>, raw: Vec<u8>, target: u32| {
            let i = views.len();
            views.push(json!({"buffer": 0, "byteOffset": bin.len(), "byteLength": raw.len(), "target": target}));
            bin.extend_from_slice(&pad4(raw, 0));
            i
        };
        for b in boxes {
            let (pos, nor, idx, min, max) = geom(b.half);
            let pv = push(&mut bin, pos.iter().flat_map(|f| f.to_le_bytes()).collect(), 34962);
            let nv = push(&mut bin, nor.iter().flat_map(|f| f.to_le_bytes()).collect(), 34962);
            let iv = push(&mut bin, idx.iter().flat_map(|f| f.to_le_bytes()).collect(), 34963);
            let a = accessors.len();
            accessors.push(json!({"bufferView": pv, "componentType": 5126, "count": pos.len() / 3, "type": "VEC3", "min": min, "max": max}));
            accessors.push(json!({"bufferView": nv, "componentType": 5126, "count": nor.len() / 3, "type": "VEC3"}));
            accessors.push(json!({"bufferView": iv, "componentType": 5123, "count": idx.len(), "type": "SCALAR"}));
            let m = materials.len();
            materials.push(json!({"name": format!("{}_mat", b.name), "pbrMetallicRoughness": {"baseColorFactor": b.color, "metallicFactor": b.metallic, "roughnessFactor": b.roughness}}));
            let me = meshes.len();
            meshes.push(json!({"name": b.name, "primitives": [{"attributes": {"POSITION": a, "NORMAL": a + 1}, "indices": a + 2, "material": m}]}));
            let mut node = json!({"name": b.name, "mesh": me, "translation": b.pos});
            if let Some(e) = &b.extras {
                node["extras"] = e.clone();
            }
            nodes.push(node);
        }
        let mut scene = json!({"name": "Scene", "nodes": (0..nodes.len()).collect::<Vec<_>>()});
        if let Some(e) = scene_extras {
            scene["extras"] = e;
        }
        let gltf = json!({
            "asset": {"version": "2.0", "generator": "perch-synthetic-fixture"},
            "scene": 0, "scenes": [scene], "nodes": nodes, "meshes": meshes, "materials": materials,
            "accessors": accessors, "bufferViews": views, "buffers": [{"byteLength": bin.len()}],
        });
        pack(&gltf, &bin)
    }

    fn part(name: &'static str, pos: [f64; 3], half: [f64; 3], color: [f64; 4], rough: f64, perch: Value) -> Box3 {
        Box3 { name, pos, half, color, metallic: 0.1, roughness: rough, extras: Some(json!({"perch": perch})) }
    }

    /// `makeCadGlb()`: 5 parts, mm, Z-up, authored explode vectors, HTML in a label and the summary.
    pub fn cad() -> Vec<u8> {
        multi_box(
            &[
                part("tub_front", [0., 0., 20.], [90., 75., 20.], [0.22, 0.48, 0.78, 1.], 0.55, json!({"part": "tub_front", "label": "Front Tub", "group": "printed", "explode": [0, 0, 0]})),
                part("deck_plate", [0., 0., 52.], [78., 65., 6.], [0.85, 0.68, 0.22, 1.], 0.55, json!({"part": "deck_plate", "label": "Electronics Deck", "group": "printed", "explode": [0, 0, 75]})),
                part("top_shell", [0., 0., 88.], [94., 78., 22.], [0.88, 0.89, 0.92, 1.], 0.55, json!({"part": "top_shell", "label": "Top Shell <img src=x onerror=window.__xss=1>", "group": "printed", "explode": [0, 0, 170]})),
                part("wheel_left", [0., 96., 30.], [32., 14., 32.], [0.16, 0.18, 0.21, 1.], 0.85, json!({"part": "wheel_left", "label": "Drive Wheel L", "group": "bought", "explode": [0, 95, 0]})),
                part("wheel_right", [0., -96., 30.], [32., 14., 32.], [0.16, 0.18, 0.21, 1.], 0.85, json!({"part": "wheel_right", "label": "Drive Wheel R", "group": "bought", "explode": [0, -95, 0]})),
            ],
            Some(json!({"perch": {"up": "Z", "summary": "Synthetic CAD assembly (5 parts, mm, Z-up) <script>window.__xss=2</script>"}})),
        )
    }

    /// `makePcbGlb()`: meter scale, +Y up, parts on both sides.
    pub fn pcb() -> Vec<u8> {
        let b = |name, pos, half, color, metallic, roughness| Box3 { name, pos, half, color, metallic, roughness, extras: None };
        multi_box(
            &[
                b("PCB_Board", [0., 0., 0.], [0.045, 0.0008, 0.030], [0.06, 0.34, 0.14, 1.], 0.1, 0.45),
                b("U1_MCU", [-0.012, 0.0022, 0.004], [0.007, 0.0014, 0.007], [0.11, 0.12, 0.14, 1.], 0.1, 0.4),
                b("J1_XT60", [0.032, 0.0048, -0.012], [0.008, 0.004, 0.005], [0.92, 0.72, 0.12, 1.], 0.1, 0.5),
                b("L1_Buck", [0.012, 0.0038, 0.012], [0.006, 0.003, 0.006], [0.32, 0.34, 0.38, 1.], 0.5, 0.4),
                b("C1_Bottom", [-0.020, -0.0020, -0.010], [0.004, 0.0012, 0.003], [0.78, 0.56, 0.26, 1.], 0.7, 0.3),
            ],
            None,
        )
    }

    /// Optional real exporter output via `PERCH_REAL_CAD_GLB` / `PERCH_REAL_PCB_GLB`.
    pub fn real() -> Vec<(&'static str, std::path::PathBuf)> {
        let cad = std::env::var_os("PERCH_REAL_CAD_GLB").map(Into::into);
        let pcb = std::env::var_os("PERCH_REAL_PCB_GLB").map(Into::into);
        [("CAD", cad), ("KiCad", pcb)].into_iter().filter_map(|(k, p)| Some((k, p?))).collect()
    }
}

/// WebGL in headless Chromium (SwiftShader), as the TS GLB tests ran it.
pub const WEBGL_ARGS: [&str; 4] = ["--enable-webgl", "--use-gl=angle", "--use-angle=swiftshader-webgl", "--enable-unsafe-swiftshader"];

/// The TS test-only WebGL lifecycle spy: counts created and explicitly lost contexts, records the
/// last `modelViewMatrix`, counts draws, can fail the next draw (`window.__failDraw`).
pub const GL_SPY: &str = r#"(() => {
    window.__glSpy = { created: 0, lost: 0 };
    const orig = HTMLCanvasElement.prototype.getContext;
    HTMLCanvasElement.prototype.getContext = function(type, attrs) {
        const ctx = orig.call(this, type, attrs);
        if (ctx && typeof type === 'string' && type.startsWith('webgl') && !ctx.__spied) {
            ctx.__spied = true;
            window.__glSpy.created++;
            const origGetExt = ctx.getExtension.bind(ctx);
            ctx.getExtension = (name) => {
                const ext = origGetExt(name);
                if (name === 'WEBGL_lose_context' && ext && !ext.__wrapped) {
                    const origLose = ext.loseContext.bind(ext);
                    ext.loseContext = () => { window.__glSpy.lost++; return origLose(); };
                    ext.__wrapped = true;
                }
                return ext;
            };
            const origLocation = ctx.getUniformLocation.bind(ctx);
            const names = new WeakMap();
            ctx.getUniformLocation = (program, name) => {
                const loc = origLocation(program, name);
                if (loc) names.set(loc, name);
                return loc;
            };
            const origMatrix = ctx.uniformMatrix4fv.bind(ctx);
            ctx.uniformMatrix4fv = (loc, transpose, values, ...args) => {
                if (names.get(loc) === window.__mvName) window.__glSpy.modelView = Array.from(values);
                return origMatrix(loc, transpose, values, ...args);
            };
            const origDraw = ctx.drawElements.bind(ctx);
            ctx.drawElements = (...args) => {
                if (window.__failDraw) { window.__failDraw = false; throw new Error('simulated first-draw error'); }
                window.__glSpy.draws = (window.__glSpy.draws || 0) + 1;
                return origDraw(...args);
            };
            window.__latestGL = ctx;
        }
        return ctx;
    };
    return true;
})()"#;

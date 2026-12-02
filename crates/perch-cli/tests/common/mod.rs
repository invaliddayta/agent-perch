//! Shared test harness (port of TS `test/common.ts`; perf-issues #3 and #5):
//! every [`TestEnv`] has its own temp root with `PERCH_HOME`, `PI_CODING_AGENT_DIR` and `HOME`, its
//! own tmux socket `perch-test-<pid>-<seq>` (killed on drop, never a shared one), and points pi at
//! this checkout's `pi-ext/perch.ts` and the freshly built `perch` binary. Nothing of the caller's
//! perch/pi environment (`PERCH_*`, `PI_*`, `TMUX*`, agent shims in PATH) leaks into it.
#![allow(dead_code)]

pub mod fake_model;
pub mod seed;
pub mod ws;

use perch_core::Paths;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// The `perch` binary under test: `PERCH_TEST_BIN` (scripts/run-tests.sh runs a snapshot, so a
/// concurrent build cannot swap it mid-run), else cargo's. Read once, before any env scrubbing.
pub fn perch_bin() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        std::env::var("PERCH_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_perch").to_string())
    })
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

pub struct TestEnv {
    pub root: PathBuf,
    pub home: PathBuf,
    pub pi_dir: PathBuf,
    pub user_home: PathBuf,
    pub socket: String,
    pub vars: Vec<(String, String)>,
    keep: bool,
}

/// Variables from the caller kept for the agents: what tmux, systemd-run and pi need to run.
const PASS: &[&str] = &[
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

impl TestEnv {
    pub fn new(tag: &str) -> TestEnv {
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let pid = std::process::id();
        let root = PathBuf::from(format!("/tmp/perch-test-{pid}-{seq}-{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        let (home, pi_dir, user_home) = (root.join("home"), root.join("pi"), root.join("user"));
        for d in [&home, &pi_dir, &user_home] {
            std::fs::create_dir_all(d).unwrap();
        }
        let socket = format!("perch-test-{pid}-{seq}");
        // Agent shims (e.g. a sleep that wakes on perch messages) change what the tests measure.
        let path = std::env::var("PATH")
            .unwrap_or_default()
            .split(':')
            .filter(|d| !d.ends_with("/.pi/agent/bin"))
            .collect::<Vec<_>>()
            .join(":");
        // The bash of a nix dev shell has no readline. When pi dies it leaves the terminal raw
        // (no ICRNL), and run.sh's `exec bash` then never sees the Enter that `resume` types.
        // Agents get the system's interactive bash, as they do outside the dev shell.
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        if Path::new("/usr/bin/bash").exists() {
            std::os::unix::fs::symlink("/usr/bin/bash", bin.join("bash")).unwrap();
        }
        let path = format!("{}:{path}", bin.display());
        let mut vars: Vec<(String, String)> = PASS
            .iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
            .collect();
        if !vars.iter().any(|(k, _)| k == "LANG") {
            vars.push(("LANG".into(), "C.UTF-8".into()));
        }
        let s = |p: &Path| p.to_string_lossy().into_owned();
        vars.extend([
            ("PATH".into(), path),
            ("HOME".into(), s(&user_home)),
            ("XDG_CONFIG_HOME".into(), s(&user_home.join(".config"))),
            ("PERCH_HOME".into(), s(&home)),
            ("PI_CODING_AGENT_DIR".into(), s(&pi_dir)),
            ("PERCH_TMUX_SOCKET".into(), socket.clone()),
            ("PERCH_EXT".into(), s(&repo_root().join("pi-ext/perch.ts"))),
            ("PERCH_BIN".into(), perch_bin().into()),
            ("PI_OFFLINE".into(), "1".into()),
            ("PI_SKIP_VERSION_CHECK".into(), "1".into()),
            ("PI_TELEMETRY".into(), "0".into()),
        ]);
        let keep = std::env::var_os("PERCH_TEST_KEEP").is_some();
        TestEnv {
            root,
            home,
            pi_dir,
            user_home,
            socket,
            vars,
            keep,
        }
    }

    pub fn set(&mut self, k: &str, v: &str) {
        self.vars.retain(|(n, _)| n != k);
        self.vars.push((k.into(), v.into()));
    }

    pub fn var(&self, k: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }

    pub fn paths(&self) -> Paths {
        Paths::new(&self.home)
    }

    /// Make this the environment of the whole test process (library calls like `launch` read
    /// `PERCH_TMUX_SOCKET`, `PATH`, `PI_CODING_AGENT_DIR` from it). Only for test binaries with a
    /// single `#[test]`: the environment is process-wide.
    pub fn apply_to_process(&self) {
        let stale: Vec<OsString> = std::env::vars_os()
            .map(|(k, _)| k)
            .filter(|k| {
                let k = k.to_string_lossy();
                k.starts_with("PERCH_")
                    || k.starts_with("PI_")
                    || k.starts_with("TMUX")
                    || k == "BASH_ENV"
            })
            .collect();
        // SAFETY: called once at the start of a single-test binary, before any other thread of the
        // test reads the environment (libtest's own threads do not).
        unsafe {
            for k in stale {
                std::env::remove_var(k);
            }
            for (k, v) in &self.vars {
                std::env::set_var(k, v);
            }
        }
    }

    /// `perch <args>` in exactly this environment.
    pub fn perch(&self, args: &[&str]) -> Command {
        let mut c = Command::new(perch_bin());
        c.args(args)
            .env_clear()
            .envs(self.vars.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.root);
        c
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.perch(args)
            .stdin(Stdio::null())
            .output()
            .expect("run perch")
    }

    pub fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        use std::io::Write;
        let mut child = self
            .perch(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    pub fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .env_clear()
            .envs(self.vars.iter().map(|(k, v)| (k, v)))
            .output()
            .expect("tmux")
    }

    pub fn pane(&self, session: &str) -> String {
        String::from_utf8_lossy(
            &self
                .tmux(&["capture-pane", "-p", "-t", &format!("={session}:")])
                .stdout,
        )
        .into_owned()
    }

    /// Every pane of the private tmux server, for failure output.
    pub fn dump(&self) -> String {
        let ls = String::from_utf8_lossy(
            &self
                .tmux(&["list-sessions", "-F", "#{session_name}"])
                .stdout,
        )
        .into_owned();
        let mut out = String::new();
        for s in ls.lines() {
            let p = self.pane(s);
            let tail: String = p
                .chars()
                .rev()
                .take(2500)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            out.push_str(&format!("--- tmux {s}\n{tail}\n"));
        }
        out
    }

    /// Poll `f` every 250 ms for at most `secs`; on timeout panic with the panes of all agents.
    pub fn until<T>(&self, what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(v) = f() {
                return v;
            }
            if Instant::now() >= end {
                panic!(
                    "timed out waiting for {what}\n{}\nroot kept: {}",
                    self.dump(),
                    self.root.display()
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Default settings with every role on the fake model (`fake/m`, no thinking level).
    pub fn fake_settings(&self, extra: serde_json::Value) {
        let mut s = serde_json::json!({
            "boss": { "model": "fake/m", "thinking": "" },
            "worker": { "model": "fake/m", "thinking": "" },
        });
        if let (Some(o), Some(e)) = (s.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        std::fs::write(self.home.join("settings.json"), s.to_string()).unwrap();
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        // PERCH_TEST_KEEP=1 keeps the root and the tmux server, to look at them after a run.
        if self.keep {
            eprintln!(
                "test root and tmux server kept: {} (tmux -L {})",
                self.root.display(),
                self.socket
            );
            return;
        }
        // The systemd scopes our agents' run.sh started (listed in this test home only): stop
        // them, so nothing a fake pi left running outlives the test.
        for n in perch_core::store::list_agents(&self.paths()) {
            let units = std::fs::read_to_string(self.paths().scopes(&n)).unwrap_or_default();
            for u in units.lines().filter(|u| u.starts_with("perch-") && u.ends_with(".scope")) {
                let _ = Command::new("systemctl").args(["--user", "stop", "--no-block", u]).stderr(Stdio::null()).status();
            }
        }
        // Our own socket only: never the default server or a shared one.
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .stderr(Stdio::null())
            .status();
        // tmux leaves the socket file behind; it is ours alone, so remove it too.
        let _ = std::fs::remove_file(tmux_socket_path(&self.socket));
        if std::thread::panicking() {
            eprintln!("test root kept: {}", self.root.display());
        } else {
            // Agents write their last status lines while they shut down: wait for their pis
            // (at most 5 s), then remove until the root stays gone.
            let pids: Vec<u32> = perch_core::store::list_agents(&self.paths())
                .iter()
                .filter_map(|n| perch_core::store::read_status(&self.paths(), n).map(|s| s.pid))
                .filter(|p| *p > 0 && *p != std::process::id())
                .collect();
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end && pids.iter().any(|p| pid_alive(*p)) {
                std::thread::sleep(Duration::from_millis(100));
            }
            for _ in 0..20 {
                let _ = std::fs::remove_dir_all(&self.root);
                std::thread::sleep(Duration::from_millis(250));
                if !self.root.exists() {
                    break;
                }
            }
        }
    }
}

/// Where tmux puts `-L <socket>`: `$TMUX_TMPDIR/tmux-<uid>/<socket>` (default /tmp).
pub fn tmux_socket_path(socket: &str) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0);
    let dir = std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into());
    Path::new(&dir).join(format!("tmux-{uid}")).join(socket)
}

pub fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

pub fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

pub fn read_jsonl(file: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// User message texts in a pi session file.
pub fn session_user_texts(file: Option<&str>) -> Vec<String> {
    let Some(f) = file else { return Vec::new() };
    read_jsonl(Path::new(f))
        .iter()
        .filter(|e| e["type"] == "message" && e["message"]["role"] == "user")
        .map(|e| fake_model::text_of(&e["message"]["content"]))
        .collect()
}

pub fn pid_alive(pid: u32) -> bool {
    perch_core::fs_util::pid_alive(pid)
}

pub fn msg(from: &str, kind: perch_types::MsgKind, text: &str) -> perch_types::Msg {
    perch_types::Msg {
        id: String::new(),
        ts: 0,
        from: from.into(),
        kind,
        text: text.into(),
        ref_id: None,
        worker: None,
        urgent: None,
        images: None,
        files: None,
        meta: None,
    }
}

/// Messages waiting in an agent's inbox (parsed), oldest first.
pub fn inbox(paths: &Paths, name: &str) -> Vec<serde_json::Value> {
    let dir = paths.inbox(name);
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.retain(|p: &PathBuf| p.extension().is_some_and(|x| x == "json"));
    files.sort();
    files
        .iter()
        .filter_map(|p| serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok())
        .collect()
}

/// TS-style checks (`ok(cond, what)`): print ✓/✗ and go on; `finish` fails the test if any failed.
#[derive(Default)]
pub struct Checks(pub Vec<String>);

impl Checks {
    pub fn ok(&mut self, cond: bool, what: impl Into<String>) {
        let what = what.into();
        eprintln!("{} {what}", if cond { "✓" } else { "✗" });
        if !cond {
            self.0.push(what);
        }
    }
    pub fn finish(self) {
        assert!(
            self.0.is_empty(),
            "failed checks:\n- {}",
            self.0.join("\n- ")
        );
    }
}

/// A `perch web` child, killed on drop, with the ports it reported (`listening <addr>` lines).
pub struct Web {
    pub child: std::process::Child,
    pub listening: Vec<std::net::SocketAddr>,
    /// stdout and stderr so far.
    pub log: std::sync::Arc<std::sync::Mutex<String>>,
}

impl Web {
    /// The first loopback port it listens on; None when it never came up (e.g. still a stub).
    pub fn port(&self) -> Option<u16> {
        self.listening
            .iter()
            .find(|a| a.ip().is_loopback())
            .map(|a| a.port())
    }
    pub fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A free loopback port (bound to 127.0.0.1:0, then released). Prefer `PERCH_PORT=0` and the
/// reported address where the server supports it.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl TestEnv {
    /// `perch web` on 127.0.0.1 port 0 (the server reports the bound address), plain HTTP, no
    /// local port. Waits up to 10 s for its `listening` lines or its exit.
    pub fn web(&self) -> Web {
        self.web_with(&[])
    }

    pub fn web_with(&self, extra: &[(&str, &str)]) -> Web {
        use std::io::BufRead;
        let mut cmd = self.perch(&["web"]);
        cmd.env("PERCH_PORT", "0")
            .env("PERCH_HOST", "127.0.0.1")
            .env("PERCH_TLS", "off")
            .env("PERCH_LOCAL_PORT", "off");
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel::<Option<std::net::SocketAddr>>();
        let (out, errp) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        for (pipe, is_out) in [
            (Box::new(out) as Box<dyn std::io::Read + Send>, true),
            (Box::new(errp), false),
        ] {
            let (log, tx) = (log.clone(), tx.clone());
            std::thread::spawn(move || {
                for l in std::io::BufReader::new(pipe).lines().map_while(Result::ok) {
                    log.lock().unwrap().push_str(&format!("{l}\n"));
                    if is_out
                        && let Some(a) = l
                            .strip_prefix("listening ")
                            .and_then(|a| a.trim().parse().ok())
                    {
                        let _ = tx.send(Some(a));
                    }
                }
                let _ = tx.send(None);
            });
        }
        drop(tx);
        let mut web = Web {
            child,
            listening: Vec::new(),
            log,
        };
        let end = Instant::now() + Duration::from_secs(10);
        let mut closed = 0;
        while closed < 2 && web.listening.is_empty() {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Some(a)) => web.listening.push(a),
                Ok(None) => closed += 1,
                Err(_) => break,
            }
        }
        // More listeners report right after the first.
        while let Ok(Some(a)) = rx.recv_timeout(Duration::from_millis(200)) {
            web.listening.push(a);
        }
        web
    }

    /// Like [`web`](Self::web), but for suites that only use the dashboard for some checks while
    /// perch-web is a stub in this tree: None (and a loud SKIPPED line) when it says so.
    pub fn web_or_skip(&self, what: &str) -> (Web, Option<u16>) {
        let mut web = self.web();
        let port = web.port();
        if port.is_none() {
            // Its pipes close a moment before it can be reaped.
            let end = Instant::now() + Duration::from_secs(3);
            while !web.exited() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(50));
            }
            let exited = web.exited();
            let log = web.log();
            assert!(
                exited && log.contains("not implemented yet"),
                "perch web did not come up: {log}"
            );
            eprintln!("SKIPPED: {what} (perch-web is not implemented in this tree)");
        }
        (web, port)
    }
}

/// One HTTP/1.1 request to 127.0.0.1:`port`; returns the status and the body parsed as JSON
/// (Null when it is not JSON). std only: the tests need nothing more.
pub fn http(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Option<(u16, serde_json::Value)> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let b = body.map(|v| v.to_string()).unwrap_or_default();
    let ct = if body.is_some() {
        "content-type: application/json\r\n"
    } else {
        ""
    };
    write!(s, "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\n{ct}content-length: {}\r\nconnection: close\r\n\r\n{b}", b.len()).ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let (head, rest) = text.split_once("\r\n\r\n")?;
    let code: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = String::new();
        let mut r = rest;
        while let Some((size, tail)) = r.split_once("\r\n") {
            let n = usize::from_str_radix(size.trim(), 16).ok()?;
            if n == 0 {
                break;
            }
            out.push_str(tail.get(..n)?);
            r = tail.get(n + 2..)?;
        }
        out
    } else {
        rest.to_string()
    };
    Some((
        code,
        serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
    ))
}

/// GET returning the JSON body of a 200 response.
pub fn http_get(port: u16, path: &str) -> Option<serde_json::Value> {
    http(port, "GET", path, None)
        .filter(|(c, _)| *c == 200)
        .map(|(_, v)| v)
}

/// One raw HTTP/1.1 request to 127.0.0.1:`port` with extra header lines and a byte body; returns
/// the status, the lower-cased head and the (de-chunked) body bytes.
pub fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Option<(u16, String, Vec<u8>)> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let mut head = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        head.push_str(&format!("host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).ok()?;
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..split]).to_ascii_lowercase();
    let rest = &buf[split + 4..];
    let code: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    let body = if head.contains("transfer-encoding: chunked") {
        let mut out = Vec::new();
        let mut r = rest;
        loop {
            let eol = r.windows(2).position(|w| w == b"\r\n")?;
            let n = usize::from_str_radix(std::str::from_utf8(&r[..eol]).ok()?.trim(), 16).ok()?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(r.get(eol + 2..eol + 2 + n)?);
            r = r.get(eol + 4 + n..)?;
        }
        out
    } else {
        rest.to_vec()
    };
    Some((code, head, body))
}

/// A solid-colour RGB PNG (stored deflate blocks, no compressor needed).
pub fn png(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, ty: &[u8], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut td = ty.to_vec();
        td.extend_from_slice(data);
        out.extend_from_slice(&td);
        out.extend_from_slice(&crc32(&td).to_be_bytes());
    }
    // Each row: filter byte 0, then the pixels.
    let row: Vec<u8> = std::iter::once(0).chain((0..w).flat_map(|_| rgb)).collect();
    let raw: Vec<u8> = row.repeat(h as usize);
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        z.extend_from_slice(&(b.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Standard base64 (no dependency for the tests).
pub fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

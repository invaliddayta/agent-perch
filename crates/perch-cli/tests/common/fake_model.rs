//! A deterministic loopback OpenAI-compatible (chat completions, SSE) model server for real `pi`
//! (no provider, no credentials, no network beyond 127.0.0.1).
//!
//! Each request is answered by a [`Brain`]: a closure that sees the parsed request and returns one
//! assistant turn (text, or tool calls). [`plan`] turns "what the newest user batch asks for" into
//! a sequence of turns, one per request, so multi-step tool use is scripted without state.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// One request as the fake model saw it.
#[derive(Debug, Clone)]
pub struct ChatReq {
    pub at: Instant,
    pub body: Value,
}

pub fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

impl ChatReq {
    pub fn messages(&self) -> &[Value] {
        self.body["messages"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    pub fn last_role(&self) -> &str {
        self.messages()
            .last()
            .and_then(|m| m["role"].as_str())
            .unwrap_or("")
    }
    /// Text of the last message if it is a user message.
    pub fn last_user(&self) -> Option<String> {
        let m = self.messages().last()?;
        (m["role"] == "user").then(|| text_of(&m["content"]))
    }
    /// The user messages after the last assistant message: what this request newly brings.
    pub fn new_users(&self) -> Vec<String> {
        let ms = self.messages();
        let start = ms
            .iter()
            .rposition(|m| m["role"] == "assistant")
            .map_or(0, |i| i + 1);
        ms[start..]
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| text_of(&m["content"]))
            .collect()
    }
    /// Images (base64 data URLs) anywhere in user messages.
    pub fn image_urls(&self) -> Vec<String> {
        let mut out = Vec::new();
        for m in self.messages() {
            if let Some(parts) = m["content"].as_array() {
                for p in parts {
                    if let Some(u) = p["image_url"]["url"].as_str() {
                        out.push(u.to_string());
                    }
                }
            }
        }
        out
    }
    pub fn tool_names(&self) -> Vec<String> {
        self.body["tools"]
            .as_array()
            .map(|ts| {
                ts.iter()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// One assistant turn.
#[derive(Debug, Clone)]
pub enum Reply {
    Text(String),
    Tools(Vec<(String, Value)>),
    /// Wait, then answer (a slow model, to keep pi busy).
    Delayed(Duration, Box<Reply>),
}

pub fn tool(name: &str, args: Value) -> Reply {
    Reply::Tools(vec![(name.to_string(), args)])
}

pub fn text(s: &str) -> Reply {
    Reply::Text(s.to_string())
}

pub type Brain = Arc<dyn Fn(&ChatReq) -> Reply + Send + Sync>;

/// Scripted turns: `script` maps the newest user batch (the consecutive user messages ending at
/// the last user message, joined by "\n") to a list of turns; the k-th assistant turn after that
/// user batch is `turns[k]`, and when the list is used up the model says "ok" and ends its turn.
pub fn plan(req: &ChatReq, script: impl Fn(&str) -> Vec<Reply>) -> Reply {
    let ms = req.messages();
    let Some(last_user) = ms.iter().rposition(|m| m["role"] == "user") else {
        return text("ok");
    };
    let mut first = last_user;
    while first > 0 && ms[first - 1]["role"] == "user" {
        first -= 1;
    }
    let batch: Vec<String> = ms[first..=last_user]
        .iter()
        .map(|m| text_of(&m["content"]))
        .collect();
    let done = ms[last_user + 1..]
        .iter()
        .filter(|m| m["role"] == "assistant")
        .count();
    script(&batch.join("\n"))
        .into_iter()
        .nth(done)
        .unwrap_or_else(|| text("ok"))
}

/// The default directives (as in the TS e2e-nodes fake model):
/// (each anywhere in a line, so "[boss] RUN: ls" works) `RUN: <cmd>` -> bash; `TOOL: <name> <json>` -> that tool; `TOOLS: [[name, {..}], ...]` -> those
/// tools one after another; `Read your brief in <path>` -> the directives in that file; else "ok".
pub fn directives(batch: &str) -> Vec<Reply> {
    let mut out = Vec::new();
    for line in batch.lines() {
        let line = line.trim();
        let after = |tag: &str| line.find(tag).map(|i| &line[i + tag.len()..]);
        if let Some(cmd) = after("RUN: ") {
            out.push(tool("bash", json!({ "command": cmd })));
        } else if let Some(rest) = after("TOOL: ") {
            if let Some((name, args)) = rest.split_once(' ')
                && let Ok(v) = serde_json::from_str::<Value>(args)
            {
                out.push(tool(name, v));
            }
        } else if let Some(rest) = after("TOOLS: ") {
            if let Ok(Value::Array(list)) = serde_json::from_str::<Value>(rest) {
                for t in list {
                    if let (Some(n), Some(a)) = (t[0].as_str(), t.get(1)) {
                        out.push(tool(n, a.clone()));
                    }
                }
            }
        } else if let Some(rest) = after("Read your brief in ") {
            let path = rest.trim_end_matches(" and start.").trim();
            if let Ok(brief) = std::fs::read_to_string(Path::new(path)) {
                out.extend(directives(&brief));
            }
        } else if let Some(t) = after("SAY: ") {
            out.push(text(&t.replace("\\n", "\n")));
        }
    }
    out
}

pub fn default_brain() -> Brain {
    Arc::new(|req: &ChatReq| plan(req, directives))
}

pub struct FakeModel {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<ChatReq>>>,
    stop: Arc<AtomicBool>,
}

impl FakeModel {
    pub fn start(brain: Brain) -> FakeModel {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake model");
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (reqs, stop2) = (requests.clone(), stop.clone());
        let calls = Arc::new(AtomicU64::new(0));
        thread::spawn(move || {
            for conn in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (brain, reqs, calls) = (brain.clone(), reqs.clone(), calls.clone());
                thread::spawn(move || {
                    let _ = serve(conn, &brain, &reqs, &calls);
                });
            }
        });
        FakeModel {
            port,
            requests,
            stop,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    pub fn requests(&self) -> Vec<ChatReq> {
        self.requests.lock().unwrap().clone()
    }

    /// Pi config for this model: `models.json` (provider `fake`, model `m`) and `settings.json`.
    pub fn write_pi_config(&self, pi_dir: &Path) {
        std::fs::create_dir_all(pi_dir).unwrap();
        let models = json!({
            "providers": { "fake": {
                "baseUrl": self.base_url(),
                "api": "openai-completions",
                "apiKey": "none",
                "compat": { "supportsStore": false, "supportsDeveloperRole": false, "supportsReasoningEffort": false, "supportsUsageInStreaming": false },
                "models": [{ "id": "m", "name": "fake", "input": ["text", "image"], "contextWindow": 100000, "maxTokens": 1000,
                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 } }]
            }}
        });
        std::fs::write(pi_dir.join("models.json"), models.to_string()).unwrap();
        let settings = json!({ "steeringMode": "all", "followUpMode": "all", "quietStartup": true, "defaultProvider": "fake", "defaultModel": "m", "defaultProjectTrust": "never" });
        std::fs::write(pi_dir.join("settings.json"), settings.to_string()).unwrap();
    }
}

impl Drop for FakeModel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port)); // wake the accept loop
    }
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    let c = json!({ "id": "c", "object": "chat.completion.chunk", "created": 0, "model": "m",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] });
    format!("data: {c}\n\n")
}

fn render(reply: &Reply, calls: &AtomicU64) -> String {
    match reply {
        Reply::Text(t) => {
            chunk(json!({ "role": "assistant", "content": t }), None)
                + &chunk(json!({}), Some("stop"))
        }
        Reply::Tools(ts) => {
            let tc: Vec<Value> = ts
                .iter()
                .enumerate()
                .map(|(i, (name, args))| {
                    let id = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    json!({ "index": i, "id": format!("call_{id}"), "type": "function",
                        "function": { "name": name, "arguments": args.to_string() } })
                })
                .collect();
            chunk(json!({ "role": "assistant", "tool_calls": tc }), None)
                + &chunk(json!({}), Some("tool_calls"))
        }
        Reply::Delayed(d, r) => {
            thread::sleep(*d);
            render(r, calls)
        }
    }
}

fn serve(
    conn: TcpStream,
    brain: &Brain,
    reqs: &Mutex<Vec<ChatReq>>,
    calls: &AtomicU64,
) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut r = BufReader::new(conn.try_clone()?);
    let mut first = String::new();
    r.read_line(&mut first)?;
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut w = conn;
    // Read the body first: closing with unread data would reset the connection.
    let mut body = vec![0u8; len.min(64 << 20)];
    r.read_exact(&mut body)?;
    if !first.starts_with("POST ") || !first.contains("/chat/completions") {
        w.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")?;
        return Ok(());
    }
    let req = ChatReq {
        at: Instant::now(),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    reqs.lock().unwrap().push(req.clone());
    let out = render(&brain(&req), calls);
    let payload = format!("{out}data: [DONE]\n\n");
    write!(
        w,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    )?;
    w.flush()
}

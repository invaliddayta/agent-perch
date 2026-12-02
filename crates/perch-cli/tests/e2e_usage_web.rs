//! The endpoint half of TS `test/usage.ts`, through a real `perch web`: the readings are in
//! `/api/usage` and in `/api/state` (what the boss and the page get), many reads ask each provider
//! once, and no token, refresh token, account id or email reaches the page or the server log.
//! Fake providers on loopback (PERCH_USAGE_*_URL), a throwaway auth.json; no network.
mod common;

use common::{TestEnv, http_get};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

const TOKEN_A: &str = "sk-ant-oat-TOKEN-AAAA";
const TOKEN_C: &str = "eyJ-TOKEN-CCCC";
const TOKEN_M: &str = "test-VIBE-KEY";

/// A loopback HTTP server answering /claude, /chatgpt, /mistral with the TS fixtures; it records
/// every request's path and lowercased headers.
/// (path, lowercased headers) of each request.
type Seen = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

fn fake_providers() -> (u16, Seen) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut line = String::new();
            if r.read_line(&mut line).is_err() {
                continue;
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            let mut headers = Vec::new();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = h.trim_end().split_once(':') {
                    let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
                    if k == "content-length" {
                        len = v.parse().unwrap_or(0);
                    }
                    headers.push((k, v));
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            s2.lock().unwrap().push((path.clone(), headers));
            let reply = match path.as_str() {
                "/claude" => json!({
                    "five_hour": null,
                    "seven_day": { "utilization": 100.0, "resets_at": "2026-11-16T21:59:59.930370+00:00" },
                    "seven_day_opus": { "utilization": 42, "resets_at": "2026-11-16T21:59:59Z" },
                    "limits": [{ "kind": "weekly_scoped", "group": "weekly", "percent": 8, "severity": "normal", "resets_at": "2026-11-16T21:59:59Z", "scope": { "model": { "id": "secret-model-id", "display_name": "Fable" } }, "is_active": false }]
                }),
                "/chatgpt" => json!({
                    "user_id": "user-SECRET", "account_id": "acct-SECRET", "email": "someone@example.com", "plan_type": "plus",
                    "rate_limit": { "limit_reached": true,
                        "primary_window": { "used_percent": 100, "limit_window_seconds": 18000, "reset_after_seconds": 8082, "reset_at": 1794584373 },
                        "secondary_window": { "used_percent": 35, "reset_at": 1795003223 } },
                    "credits": { "has_credits": true, "unlimited": false, "balance": "64060.4291620000" }
                }),
                "/mistral" => json!({
                    "vibe_budget": { "usage_percentage": 37.25, "reset_at": "2026-12-01T01:00:00+01:00", "initial_budget": 8, "payg_enabled": true },
                    "api_budget": { "usage_percentage": 81 }, "email": "vibe@example.net"
                }),
                _ => Value::Null,
            };
            let (status, body) = if reply.is_null() { ("404 Not Found", "unexpected route".to_string()) } else { ("200 OK", reply.to_string()) };
            let mut c = c;
            let _ = write!(c, "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    (port, seen)
}

#[test]
fn usage_readings_in_api_usage_and_state_without_secrets() {
    let env = TestEnv::new("usage-web");
    let (fport, seen) = fake_providers();
    let auth = env.root.join("auth.json");
    let now = perch_core::fs_util::now_ms();
    std::fs::write(
        &auth,
        json!({
            "anthropic": { "type": "oauth", "access": TOKEN_A, "refresh": "REFRESH-A", "expires": now + 3_600_000 },
            "openai-codex": { "type": "oauth", "access": TOKEN_C, "refresh": "REFRESH-C", "expires": now + 3_600_000, "accountId": "acct-SECRET" },
            "mistral": { "type": "oauth", "access": TOKEN_M, "refresh": "", "expires": 4_102_444_800_000u64 }
        })
        .to_string(),
    )
    .unwrap();
    let url = |p: &str| format!("http://127.0.0.1:{fport}/{p}");
    let (claude, chatgpt, mistral) = (url("claude"), url("chatgpt"), url("mistral"));
    let web = env.web_with(&[
            ("PERCH_USAGE_AUTH", auth.to_str().unwrap()),
            ("PERCH_USAGE_CLAUDE_URL", &claude),
            ("PERCH_USAGE_CHATGPT_URL", &chatgpt),
            ("PERCH_USAGE_MISTRAL_URL", &mistral),
            ("MISTRAL_API_KEY", "STUDIO-ENV-KEY"),
    ]);
    let port = web.port().unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()));

    let _ = http_get(port, "/api/state"); // starts the first readings
    let u1 = env.until("three readings", 20, || {
        let u = http_get(port, "/api/usage")?["usage"].clone();
        let ok = |i: usize| u[i]["status"] == "ok";
        (ok(0) && ok(1) && ok(2)).then_some(u)
    });
    assert_eq!(u1.as_array().map(Vec::len), Some(3), "{u1}");
    assert_eq!(u1[0]["week"]["percent"], 100.0, "claude {}", u1[0]);
    assert_eq!((u1[1]["fiveHour"]["percent"].as_f64(), u1[1]["plan"].as_str()), (Some(100.0), Some("Plus")), "chatgpt {}", u1[1]);
    assert_eq!(u1[2]["allowance"]["percent"], 37.25, "mistral {}", u1[2]);
    assert!(now.abs_diff(u1[2]["at"].as_u64().unwrap_or(0)) < 30_000, "observation timestamp {}", u1[2]);
    let st = http_get(port, "/api/state").expect("state");
    assert_eq!(st["usage"][1]["week"]["percent"], 35.0, "readings in /api/state for the boss");
    assert_eq!(st["usage"].as_array().unwrap().iter().find(|u| u["id"] == "mistral").map(|u| u["allowance"]["percent"].clone()), Some(json!(37.25)));

    // Asked with the right credentials and identities.
    let seen = seen.lock().unwrap().clone();
    let hdr = |p: &str, k: &str| seen.iter().find(|(q, _)| q == p).and_then(|(_, h)| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()));
    assert_eq!(hdr("/claude", "authorization"), Some(format!("Bearer {TOKEN_A}")));
    assert_eq!(hdr("/claude", "anthropic-beta").as_deref(), Some("oauth-2025-04-20"));
    assert_eq!(hdr("/chatgpt", "authorization"), Some(format!("Bearer {TOKEN_C}")));
    assert_eq!(hdr("/chatgpt", "chatgpt-account-id").as_deref(), Some("acct-SECRET"));
    assert_eq!(hdr("/mistral", "authorization"), Some(format!("Bearer {TOKEN_M}")));
    assert_eq!(hdr("/mistral", "user-agent").as_deref(), Some("pi-mistral-vibe/1"));
    // Cached: many reads, one request each.
    for _ in 0..5 {
        let _ = http_get(port, "/api/usage");
    }
    let _ = http_get(port, "/api/state");
    let n = |p: &str| seen.iter().filter(|(q, _)| q == p).count();
    assert_eq!((n("/claude"), n("/chatgpt"), n("/mistral")), (1, 1, 1));
    assert_eq!(seen.len(), 3, "nothing else asked: {:?}", seen.iter().map(|(p, _)| p).collect::<Vec<_>>());

    // Nothing secret in what the page gets or in the server log.
    let page = format!("{u1}{st}");
    let log = web.log();
    for secret in [TOKEN_A, TOKEN_C, TOKEN_M, "REFRESH", "STUDIO-", "acct-SECRET", "user-SECRET", "example.com", "example.net", "secret-model-id"] {
        assert!(!page.contains(secret), "{secret} reached the page");
        assert!(!log.contains(secret), "{secret} in the server log:\n{log}");
    }
    for word in ["TOKEN", "test-VIBE-KEY"] {
        assert!(!log.contains(word), "{word} in the server log");
    }
}

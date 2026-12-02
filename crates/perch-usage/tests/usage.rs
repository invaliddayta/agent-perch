//! Integration tests for provider usage/quota parsing and caching.
//! using loopback Axum (`127.0.0.1:0`) and injectable clock (zero real 30s sleeps).

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::DateTime;
use perch_usage::{
    level, parse_chatgpt_at, parse_claude, parse_mistral, reset_text,
    UsageConfig, UsageService, MISTRAL_VIBE_EXPIRES_MS,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

const TOKEN_A: &str = "sk-ant-oat-TOKEN-AAAA";
const TOKEN_C: &str = "eyJ-TOKEN-CCCC";
const TOKEN_M: &str = "test-VIBE-KEY";

fn ts(iso: &str) -> u64 {
    DateTime::parse_from_rfc3339(iso)
        .unwrap()
        .timestamp_millis() as u64
}

fn claude_fixture() -> Value {
    json!({
        "five_hour": null,
        "seven_day": { "utilization": 100.0, "resets_at": "2026-11-16T21:59:59.930370+00:00" },
        "seven_day_opus": { "utilization": 42, "resets_at": "2026-11-16T21:59:59Z" },
        "seven_day_sonnet": null,
        "extra_usage": { "is_enabled": false, "monthly_limit": null, "used_credits": null },
        "limits": [
            { "kind": "weekly_all", "group": "weekly", "percent": 100, "severity": "critical", "resets_at": "2026-11-16T21:59:59Z", "scope": null, "is_active": true },
            { "kind": "weekly_scoped", "group": "weekly", "percent": 8, "severity": "normal", "resets_at": "2026-11-16T21:59:59Z", "scope": { "model": { "id": "secret-model-id", "display_name": "Fable" } }, "is_active": false }
        ],
        "some_new_field": { "whatever": 1 }
    })
}

fn chatgpt_fixture() -> Value {
    json!({
        "user_id": "user-SECRET",
        "account_id": "acct-SECRET",
        "email": "someone@example.com",
        "plan_type": "plus",
        "rate_limit": {
            "limit_reached": true,
            "primary_window": { "used_percent": 100, "limit_window_seconds": 18000, "reset_after_seconds": 8082, "reset_at": 1794584373 },
            "secondary_window": { "used_percent": 35, "reset_at": 1795003223 }
        },
        "credits": { "has_credits": true, "unlimited": false, "balance": "64060.4291620000" }
    })
}

fn mistral_fixture() -> Value {
    json!({
        "vibe_budget": { "usage_percentage": 37.25, "reset_at": "2026-12-01T01:00:00+01:00", "initial_budget": 8, "payg_enabled": true },
        "api_budget": { "usage_percentage": 81 },
        "email": "vibe@example.net"
    })
}

// ---------------------------------------------------------------- parsing tests

#[test]
fn parse_claude_parity() {
    let c = parse_claude(&claude_fixture());
    assert_eq!(c.five_hour.as_ref().unwrap().percent, None);
    assert_eq!(c.week.as_ref().unwrap().percent, Some(100.0));
    assert_eq!(
        c.week.as_ref().unwrap().resets_at,
        Some(ts("2026-11-16T21:59:59.930Z"))
    );
    assert_eq!(c.limit_reached, Some(true));
    assert!(c
        .details
        .iter()
        .any(|d| d.label == "Opus, week" && d.value == "42%"));
    assert!(c
        .details
        .iter()
        .any(|d| d.label == "Fable, week" && d.value == "8%"));
    assert!(c
        .details
        .iter()
        .any(|d| d.label == "Extra usage" && d.value == "off"));
    let serialized = serde_json::to_string(&c.to_subscription("ok", Some(1), None)).unwrap();
    assert!(!serialized.contains("secret-model-id"));

    let c2 = parse_claude(&json!({
        "five_hour": { "utilization": "12.5", "resets_at": "bogus" },
        "seven_day": { "utilization": 30 },
        "limits": "nope"
    }));
    assert_eq!(c2.five_hour.as_ref().unwrap().percent, Some(12.5));
    assert_eq!(c2.five_hour.as_ref().unwrap().resets_at, None);
    assert_eq!(c2.limit_reached, Some(false));

    assert_eq!(parse_claude(&Value::Null).week.unwrap().percent, None);
    assert!(parse_claude(&json!([1, 2])).details.is_empty());
}

#[test]
fn parse_chatgpt_parity() {
    let now = 1_794_500_000_000u64;
    let g = parse_chatgpt_at(&chatgpt_fixture(), now);
    assert_eq!(g.plan.as_deref(), Some("Plus"));
    assert_eq!(g.five_hour.as_ref().unwrap().percent, Some(100.0));
    assert_eq!(g.five_hour.as_ref().unwrap().resets_at, Some(1_794_584_373_000));
    assert_eq!(g.week.as_ref().unwrap().percent, Some(35.0));
    assert_eq!(g.limit_reached, Some(true));
    assert!(g
        .details
        .iter()
        .any(|d| d.label == "Credits" && d.value == "64,060"));
    let serialized = serde_json::to_string(&g.to_subscription("ok", Some(1), None)).unwrap();
    assert!(!serialized.contains("SECRET") && !serialized.contains("example.com"));

    let g2 = parse_chatgpt_at(
        &json!({ "rate_limit": { "primary_window": { "used_percent": 5, "reset_after_seconds": 60 } } }),
        now,
    );
    assert_eq!(g2.five_hour.as_ref().unwrap().percent, Some(5.0));
    assert_eq!(g2.five_hour.as_ref().unwrap().resets_at, Some(now + 60_000));
    assert_eq!(g2.week.as_ref().unwrap().percent, None);
}

#[test]
fn parse_mistral_parity() {
    let fixture = mistral_fixture();
    let m = parse_mistral(&fixture).unwrap();
    assert_eq!(m.allowance.as_ref().unwrap().percent, Some(37.25));
    assert_eq!(
        m.allowance.as_ref().unwrap().resets_at,
        Some(ts("2026-12-01T00:00:00Z"))
    );
    let serialized = serde_json::to_string(&m.to_subscription("ok", Some(1), None)).unwrap();
    for forbidden in ["initial_budget", "payg_enabled", "api_budget", "example.net"] {
        assert!(!serialized.contains(forbidden));
    }
    assert!(m.plan.is_none() && m.details.is_empty());

    for pct in [0.0, 100.0] {
        let mut vb = fixture["vibe_budget"].clone();
        vb["usage_percentage"] = json!(pct);
        let v = parse_mistral(&json!({ "vibe_budget": vb })).unwrap();
        assert_eq!(v.allowance.as_ref().unwrap().percent, Some(pct));
        assert_eq!(v.limit_reached, Some(pct == 100.0));
    }

    let invalid_budgets = vec![
        Value::Null,
        json!({}),
        json!({ "usage_percentage": 60 }),
        json!({ "usage_percentage": -1, "reset_at": "2026-12-01T01:00:00+01:00" }),
        json!({ "usage_percentage": 101, "reset_at": "2026-12-01T01:00:00+01:00" }),
        json!({ "usage_percentage": "12", "reset_at": "2026-12-01T01:00:00+01:00" }),
        json!({ "usage_percentage": null, "reset_at": "2026-12-01T01:00:00+01:00" }),
        json!({ "usage_percentage": 50, "reset_at": "tomorrow" }),
        json!({ "usage_percentage": 50, "reset_at": "2026-12-01" }),
        json!({ "usage_percentage": 50, "reset_at": "2026-12-01T00:00:00" }),
        json!({ "usage_percentage": 50, "reset_at": "2026-11-31T00:00:00Z" }),
        json!({ "usage_percentage": 50, "reset_at": "2026-12-01T24:00:00Z" }),
    ];
    for budget in invalid_budgets {
        let err = parse_mistral(&json!({
            "vibe_budget": budget,
            "api_budget": fixture["vibe_budget"]
        }))
        .unwrap_err();
        assert_eq!(err, "no valid Vibe Code allowance and reset");
    }
}

// ---------------------------------------------------------------- reset text

#[test]
fn reset_text_formatting() {
    let t0 = ts("2026-11-13T12:00:00Z");
    assert_eq!(
        reset_text(Some(t0 + (2 * 60 + 15) * 60_000), t0),
        "in 2 h 15 min"
    );
    assert_eq!(
        reset_text(Some(t0 + 45 * 60_000 - 5000), t0),
        "in 45 min"
    );
    assert_eq!(reset_text(Some(t0 + 3 * 3_600_000), t0), "in 3 h");
    assert_eq!(
        perch_usage::fmt::reset_text_in(Some(ts("2026-11-16T21:59:59Z")), t0, &chrono::Utc),
        "Mon 22:00"
    );
    assert_eq!(reset_text(Some(t0), t0), "now");
    assert_eq!(reset_text(None, t0), "");

    assert_eq!(level(None), "");
    assert_eq!(level(Some(79.9)), "");
    assert_eq!(level(Some(80.0)), "warn");
    assert_eq!(level(Some(100.0)), "crit");
}

// ---------------------------------------------------------------- loopback Axum integration test

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatgptMode {
    Ok,
    Err500,
    Html,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MistralMode {
    Ok,
    Redirect,
}

struct MockState {
    hits_claude: AtomicUsize,
    hits_chatgpt: AtomicUsize,
    hits_mistral: AtomicUsize,
    hits_unexpected: AtomicUsize,
    chatgpt_mode: Mutex<ChatgptMode>,
    mistral_mode: Mutex<MistralMode>,
    headers_seen: Mutex<Vec<HashMap<String, String>>>,
}

fn record_headers(st: &MockState, headers: &HeaderMap) {
    let mut map = HashMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            map.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }
    st.headers_seen.lock().unwrap().push(map);
}

async fn handle_claude(State(st): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    record_headers(&st, &headers);
    st.hits_claude.fetch_add(1, Ordering::SeqCst);
    axum::Json(claude_fixture()).into_response()
}

async fn handle_chatgpt(State(st): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    record_headers(&st, &headers);
    st.hits_chatgpt.fetch_add(1, Ordering::SeqCst);
    match *st.chatgpt_mode.lock().unwrap() {
        ChatgptMode::Ok => axum::Json(chatgpt_fixture()).into_response(),
        ChatgptMode::Err500 => (StatusCode::INTERNAL_SERVER_ERROR, "oops").into_response(),
        ChatgptMode::Html => (
            StatusCode::OK,
            [("content-type", "text/html")],
            "<html>login</html>",
        )
            .into_response(),
    }
}

async fn handle_mistral(State(st): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    record_headers(&st, &headers);
    st.hits_mistral.fetch_add(1, Ordering::SeqCst);
    match *st.mistral_mode.lock().unwrap() {
        MistralMode::Ok => axum::Json(mistral_fixture()).into_response(),
        MistralMode::Redirect => (
            StatusCode::FOUND,
            [("location", "/not-a-budget-endpoint")],
            "",
        )
            .into_response(),
    }
}

async fn handle_fallback(State(st): State<Arc<MockState>>) -> Response {
    st.hits_unexpected.fetch_add(1, Ordering::SeqCst);
    (StatusCode::NOT_FOUND, "unexpected route").into_response()
}

#[tokio::test]
async fn end_to_end_cache_cooldown_failures_429_and_credential_isolation() {
    let tmp = TempDir::new().unwrap();
    let auth_file = tmp.path().join("auth.json");

    let clock_ms = Arc::new(AtomicU64::new(ts("2026-11-15T12:00:00Z")));
    let write_auth = |claude_expires: u64, studio: bool| {
        let now = clock_ms.load(Ordering::SeqCst);
        let obj = json!({
            "anthropic": { "type": "oauth", "access": TOKEN_A, "refresh": "REFRESH-A", "expires": claude_expires },
            "openai-codex": { "type": "oauth", "access": TOKEN_C, "refresh": "REFRESH-C", "expires": now + 3_600_000, "accountId": "acct-SECRET" },
            "mistral": if studio {
                json!({ "type": "api_key", "key": "STUDIO-KEY" })
            } else {
                json!({ "type": "oauth", "access": TOKEN_M, "refresh": "", "expires": MISTRAL_VIBE_EXPIRES_MS })
            }
        });
        fs::write(&auth_file, serde_json::to_string(&obj).unwrap()).unwrap();
    };
    write_auth(clock_ms.load(Ordering::SeqCst) + 3_600_000, false);

    let mock = Arc::new(MockState {
        hits_claude: AtomicUsize::new(0),
        hits_chatgpt: AtomicUsize::new(0),
        hits_mistral: AtomicUsize::new(0),
        hits_unexpected: AtomicUsize::new(0),
        chatgpt_mode: Mutex::new(ChatgptMode::Ok),
        mistral_mode: Mutex::new(MistralMode::Ok),
        headers_seen: Mutex::new(Vec::new()),
    });

    let app = Router::new()
        .route("/claude", get(handle_claude))
        .route("/chatgpt", get(handle_chatgpt))
        .route("/mistral", get(handle_mistral))
        .fallback(handle_fallback)
        .with_state(Arc::clone(&mock));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let clock_c = Arc::clone(&clock_ms);
    let svc = UsageService::new(UsageConfig {
        auth_path: auth_file.clone(),
        claude_url: format!("http://{addr}/claude"),
        chatgpt_url: format!("http://{addr}/chatgpt"),
        mistral_url: format!("http://{addr}/mistral"),
        timeout: Duration::from_secs(10),
        clock: Arc::new(move || clock_c.load(Ordering::SeqCst)),
    });

    let u1 = svc.usage_ready().await;
    assert_eq!(u1.len(), 3);
    assert!(u1.iter().all(|s| s.status == "ok"));
    assert_eq!(u1[0].week.as_ref().unwrap().percent, Some(100.0));
    assert_eq!(u1[1].five_hour.as_ref().unwrap().percent, Some(100.0));
    assert_eq!(u1[1].week.as_ref().unwrap().percent, Some(35.0));
    assert_eq!(u1[1].plan.as_deref(), Some("Plus"));
    assert_eq!(u1[2].allowance.as_ref().unwrap().percent, Some(37.25));
    assert_eq!(u1[2].at, Some(clock_ms.load(Ordering::SeqCst)));

    // Zero credential / account / email leakage in serialized output
    let everything = serde_json::to_string(&u1).unwrap();
    for secret in [
        TOKEN_A,
        TOKEN_C,
        TOKEN_M,
        "STUDIO-",
        "REFRESH",
        "acct-SECRET",
        "user-SECRET",
        "example.com",
        "example.net",
    ] {
        assert!(!everything.contains(secret), "leaked secret: {secret}");
    }

    // Verify headers sent
    {
        let seen = mock.headers_seen.lock().unwrap();
        let cl = seen.iter().find(|h| h.contains_key("anthropic-beta")).unwrap();
        assert_eq!(
            cl.get("authorization").map(String::as_str),
            Some(format!("Bearer {TOKEN_A}").as_str())
        );
        assert_eq!(
            cl.get("anthropic-beta").map(String::as_str),
            Some("oauth-2025-04-20")
        );
        let cg = seen
            .iter()
            .find(|h| h.contains_key("chatgpt-account-id"))
            .unwrap();
        assert_eq!(
            cg.get("authorization").map(String::as_str),
            Some(format!("Bearer {TOKEN_C}").as_str())
        );
        assert_eq!(
            cg.get("chatgpt-account-id").map(String::as_str),
            Some("acct-SECRET")
        );
        assert!(seen.iter().any(|h| {
            h.get("authorization").map(String::as_str)
                == Some(format!("Bearer {TOKEN_M}").as_str())
                && h.get("user-agent").map(String::as_str) == Some("pi-mistral-vibe/1")
        }));
    }

    // Cached reads & immediate manual refresh within 30s hit nobody
    for _ in 0..5 {
        let _ = svc.usage_ready().await;
    }
    assert_eq!(mock.hits_claude.load(Ordering::SeqCst), 1);
    assert_eq!(mock.hits_chatgpt.load(Ordering::SeqCst), 1);
    assert_eq!(mock.hits_mistral.load(Ordering::SeqCst), 1);

    let _ = svc.refresh_usage().await;
    assert_eq!(
        (
            mock.hits_claude.load(Ordering::SeqCst),
            mock.hits_chatgpt.load(Ordering::SeqCst),
            mock.hits_mistral.load(Ordering::SeqCst),
            mock.hits_unexpected.load(Ordering::SeqCst),
        ),
        (1, 1, 1, 0)
    );

    // Advance injectable clock by 30.5s (no real sleep!): failures keep last good reading
    clock_ms.fetch_add(30_500, Ordering::SeqCst);
    *mock.chatgpt_mode.lock().unwrap() = ChatgptMode::Err500;
    *mock.mistral_mode.lock().unwrap() = MistralMode::Redirect;
    write_auth(clock_ms.load(Ordering::SeqCst) - 1000, false);

    let u2 = svc.refresh_usage().await;
    assert_eq!(u2[1].status, "unavailable");
    assert!(u2[1].error.as_deref().unwrap().contains("500"));
    assert_eq!(u2[1].week.as_ref().unwrap().percent, Some(35.0));
    assert_eq!(u2[1].at, u1[1].at);

    assert_eq!(u2[0].status, "expired");
    assert!(u2[0]
        .error
        .as_deref()
        .unwrap()
        .contains("renews on the next pi use"));
    assert_eq!(mock.hits_claude.load(Ordering::SeqCst), 1);

    assert_eq!(u2[2].status, "unavailable");
    assert!(u2[2].error.as_deref().unwrap().contains("302"));
    assert_eq!(u2[2].allowance.as_ref().unwrap().percent, Some(37.25));
    assert_eq!(u2[2].at, u1[2].at);
    assert_eq!(mock.hits_unexpected.load(Ordering::SeqCst), 0);

    // Advance another 30.5s (total 61s): ChatGPT HTML, Mistral Studio key clears good
    clock_ms.fetch_add(30_500, Ordering::SeqCst);
    *mock.chatgpt_mode.lock().unwrap() = ChatgptMode::Html;
    write_auth(clock_ms.load(Ordering::SeqCst) - 1000, true);

    let u3 = svc.refresh_usage().await;
    assert_eq!(u3[1].status, "unavailable");
    assert_eq!(u3[1].error.as_deref(), Some("unexpected answer (not JSON)"));
    assert_eq!(u3[1].week.as_ref().unwrap().percent, Some(35.0));

    assert_eq!(u3[2].status, "unavailable");
    assert_eq!(u3[2].error.as_deref(), Some("No Pi Vibe login"));
    assert!(u3[2].allowance.is_none());
    assert!(u3[2].at.is_none());
    assert_eq!(mock.hits_mistral.load(Ordering::SeqCst), 2);

    server.abort();
}

#[tokio::test]
async fn timeout_401_missing_account_id_and_empty_usage_errors() {
    let tmp = TempDir::new().unwrap();
    let auth_file = tmp.path().join("auth.json");
    let now = ts("2026-11-15T12:00:00Z");
    fs::write(
        &auth_file,
        serde_json::to_string(&json!({
            "anthropic": { "type": "oauth", "access": "tok-a", "expires": now + 3_600_000 },
            "openai-codex": { "type": "oauth", "access": "tok-c", "expires": now + 3_600_000 },
            "mistral": { "type": "oauth", "access": "tok-m", "refresh": "", "expires": MISTRAL_VIBE_EXPIRES_MS }
        }))
        .unwrap(),
    )
    .unwrap();

    let app = Router::new()
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                axum::Json(claude_fixture())
            }),
        )
        .route("/unauth", get(|| async { (StatusCode::UNAUTHORIZED, "no") }));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let svc = UsageService::new(UsageConfig {
        auth_path: auth_file,
        claude_url: format!("http://{addr}/slow"),
        chatgpt_url: format!("http://{addr}/unauth"),
        mistral_url: format!("http://{addr}/unauth"),
        timeout: Duration::from_millis(80),
        clock: Arc::new(move || now),
    });

    let subs = svc.usage_ready().await;
    assert_eq!(subs[0].status, "unavailable");
    assert_eq!(subs[0].error.as_deref(), Some("no answer"));
    assert_eq!(subs[1].status, "unavailable");
    assert_eq!(subs[1].error.as_deref(), Some("no account id in pi's login"));
    assert_eq!(subs[2].status, "unavailable");
    assert_eq!(subs[2].error.as_deref(), Some("not authorized (401)"));

    server.abort();
}

#[tokio::test]
async fn retry_after_http_date_empty_usage_and_missing_claude_cred_behavior() {
    let tmp = TempDir::new().unwrap();
    let auth_file = tmp.path().join("auth.json");
    let clock_ms = Arc::new(AtomicU64::new(ts("2026-11-15T12:00:00Z")));

    let now = clock_ms.load(Ordering::SeqCst);
    let obj = json!({
        "anthropic": { "type": "oauth", "access": TOKEN_A, "expires": now + 3_600_000 },
        "mistral": { "type": "oauth", "access": TOKEN_M, "refresh": "", "expires": MISTRAL_VIBE_EXPIRES_MS }
    });
    fs::write(&auth_file, serde_json::to_string(&obj).unwrap()).unwrap();

    let mistral_hits = Arc::new(AtomicUsize::new(0));
    let mh = Arc::clone(&mistral_hits);
    let app = Router::new()
        .route("/claude-empty", get(|| async { axum::Json(json!({})) }))
        .route(
            "/mistral-429-date",
            get(move || {
                let mh = Arc::clone(&mh);
                async move {
                    mh.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "Sun, 15 Nov 2026 12:30:00 GMT")],
                        "busy",
                    )
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let clock_c = Arc::clone(&clock_ms);
    let svc = UsageService::new(UsageConfig {
        auth_path: auth_file.clone(),
        claude_url: format!("http://{addr}/claude-empty"),
        chatgpt_url: format!("http://{addr}/claude-empty"),
        mistral_url: format!("http://{addr}/mistral-429-date"),
        timeout: Duration::from_secs(10),
        clock: Arc::new(move || clock_c.load(Ordering::SeqCst)),
    });

    let u1 = svc.usage_ready().await;
    assert_eq!(u1[0].status, "unavailable");
    assert_eq!(u1[0].error.as_deref(), Some("no usage in the answer"));
    assert_eq!(u1[1].status, "none");
    assert_eq!(u1[1].error.as_deref(), Some("not logged in with pi"));
    assert_eq!(u1[2].status, "unavailable");
    assert_eq!(u1[2].error.as_deref(), Some("HTTP 429"));
    assert_eq!(mistral_hits.load(Ordering::SeqCst), 1);

    // 25 min later (< 12:30:00 GMT Retry-After) -> still blocked
    clock_ms.fetch_add(25 * 60_000, Ordering::SeqCst);
    let _ = svc.refresh_usage().await;
    assert_eq!(mistral_hits.load(Ordering::SeqCst), 1);

    // 6 more min later (12:31:00 GMT > 12:30:00 GMT) -> allowed to retry
    clock_ms.fetch_add(6 * 60_000, Ordering::SeqCst);
    let _ = svc.refresh_usage().await;
    assert_eq!(mistral_hits.load(Ordering::SeqCst), 2);

    server.abort();
}

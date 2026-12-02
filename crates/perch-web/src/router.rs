//! Every route of `web/server.ts`, in its order, with its methods, JSON shapes, statuses and
//! error texts. Security headers go on every response (see `http::with_security_headers`).

// Handlers return a ready response as their error (a `Resp` is 128 bytes; boxing buys nothing).
#![allow(clippy::result_large_err)]

use crate::app::{App, PendingAdopt};
use crate::http::{self, Query, Resp};
use crate::snapshot;
use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::FromRequestParts;
use axum::http::{Method, Request};
use perch_core::fs_util::{now_ms, read_json, write_json};
use perch_core::paths::Paths;
use perch_core::store::{
    self, append_chat, file_note, image_ext_for_mime, image_note, is_valid_name, is_valid_question_id, live_status,
    load_settings, presences, read_status, save_image, send_msg, user_name,
};
use perch_types::{ChatLine, Msg, MsgKind, Question, QuestionAnswer, Role, State, BOSS};
use serde_json::{json, Value};
use std::sync::Arc;

/// Per-connection facts the router needs.
#[derive(Clone, Copy, Debug)]
pub struct Conn {
    pub https: bool,
}

pub async fn handle(app: Arc<App>, req: Request<Body>) -> Resp {
    http::with_security_headers(route(app, req).await)
}

pub async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.expect("blocking task")
}

/// `body()`: the JSON body, or `{}` when it is not JSON. `Err` when over the body limit.
async fn body(app: &App, b: Body) -> Result<Value, Resp> {
    match axum::body::to_bytes(b, (64u64 << 20).max(app.cfg.upload_max + (1 << 20)) as usize).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))),
        Err(_) => Err(http::text(413, "Payload Too Large")),
    }
}

macro_rules! body {
    ($app:expr, $b:expr) => {
        match body(&$app, $b).await {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// A chat line; `append_chat` stamps it.
pub fn chat_line(from: &str, text: String, worker: Option<String>) -> ChatLine {
    ChatLine { from: from.into(), text, worker, ..Default::default() }
}

pub fn chat(paths: &Paths, from: &str, text: String, worker: Option<String>) {
    let _ = append_chat(paths, chat_line(from, text, worker));
}

fn take_ids(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

/// TS `Number(x) || 0`.
fn js_number_or0(s: Option<&str>) -> f64 {
    let t = s.unwrap_or("").trim();
    if t.is_empty() {
        return 0.0;
    }
    let v: f64 = t.parse().unwrap_or(f64::NAN);
    if v.is_nan() { 0.0 } else { v }
}

async fn route(app: Arc<App>, req: Request<Body>) -> Resp {
    let (mut parts, b) = req.into_parts();
    let conn = parts.extensions.get::<Conn>().copied().unwrap_or(Conn { https: false });
    let method = parts.method.clone();
    let headers = parts.headers.clone();
    let path = http::normalize_path(parts.uri.path());
    let q = Query::parse(parts.uri.query());
    let route = format!("{method} {path}");

    if !app.known_host(http::header_str(&headers, "host")) {
        return http::text(421, "unknown host name (PERCH_HOSTNAMES)\n");
    }
    // Native media GETs and HEADs do not always send Origin; respect Fetch Metadata too.
    if let Some((id, index)) = review_path(&path)
        && (method == Method::GET || method == Method::HEAD)
    {
        let site = http::header_str(&headers, "sec-fetch-site");
        if site.is_some_and(|s| s != "same-origin" && s != "none") || (headers.contains_key("origin") && !http::same_origin(&headers)) {
            return http::err("cross-origin media refused", 403);
        }
        let (a, m, h, id) = (app.clone(), method.clone(), headers.clone(), id.to_string());
        return blocking(move || crate::review_media::review_media(&a.paths, &m, &h, &id, index)).await;
    }
    if method != Method::GET && !http::same_origin(&headers) {
        return http::err("cross-origin request refused", 403);
    }
    if path == "/api/stt" || path == "/api/term" {
        let stt = path == "/api/stt";
        if !http::same_origin(&headers) {
            return http::err(if stt { "cross-origin speech refused" } else { "cross-origin terminal refused" }, 403);
        }
        let data = if stt {
            None
        } else {
            let (a, q2) = (app.clone(), q.clone());
            match blocking(move || crate::term::term_data(&a, &q2)).await {
                Ok(d) => Some(d),
                Err(e) => return http::bad(e),
            }
        };
        let Ok(ws) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
            return http::bad("websocket upgrade failed");
        };
        let ws = ws.max_message_size(1 << 20).max_frame_size(1 << 20);
        return match data {
            None => ws.on_upgrade(move |s| crate::stt::run(app, s)),
            Some(d) => ws.on_upgrade(move |s| crate::term::run(app, s, d)),
        };
    }
    let gzip = crate::statics::accepts_gzip(http::header_str(&headers, "accept-encoding"));
    if method == Method::GET {
        if let Some(rel) = path.strip_prefix("/assets/") {
            let root = app.dist.join("assets");
            let cache = crate::statics::asset_cache(rel);
            let rel = rel.to_string();
            return blocking(move || crate::statics::serve_dist(&root, &rel, cache, gzip)).await;
        }
        if let Some(name) = path.strip_prefix("/media/") {
            if !store::is_valid_media_name(name) {
                return http::not_found();
            }
            let (a, name) = (app.clone(), name.to_string());
            return blocking(move || {
                // An archived upload comes back on first use.
                if !a.paths.media(&name).exists() {
                    let _ = perch_core::uploads::restore(&a.paths, &format!("media/{name}"));
                }
                crate::statics::serve_file(&a.paths.media_dir(), &name, "private, max-age=31536000, immutable")
            })
            .await;
        }
        if let Some(name) = path.strip_prefix("/files/") {
            let (a, name) = (app.clone(), name.to_string());
            return blocking(move || crate::files::download(&a.paths, &name)).await;
        }
        if let Some(rel) = path.strip_prefix("/fonts/") {
            let (root, rel) = (app.dist.join("fonts"), rel.to_string());
            return blocking(move || crate::statics::serve_file(&root, &rel, "public, max-age=31536000, immutable")).await;
        }
        if let Some(cache) = root_static(&path) {
            let (root, rel) = (app.dist.clone(), path[1..].to_string());
            return blocking(move || crate::statics::serve_dist(&root, &rel, cache, gzip)).await;
        }
    }

    // The biometric approval relay: signed and encrypted end to end, perch only forwards.
    if let Some((id, act)) = approvals_path(&path) {
        let out = |r: Result<perch_types::Approval, String>| match r {
            Err(e) => http::bad(e),
            Ok(a) => {
                app.push();
                http::ok(&a)
            }
        };
        return match (id, act, &method) {
            (None, None, &Method::GET) => http::ok(&json!({ "approvals": app.approvals.list_approvals(false) })),
            (None, None, &Method::POST) => {
                let b = body!(app, b);
                out(app.approvals.queue(&b))
            }
            (Some(id), None, &Method::GET) => {
                let wait = js_number_or0(q.get("wait"));
                http::found(app.approvals.get_approval(id, wait).await, "no such request")
            }
            (Some(id), Some("answer"), &Method::POST) => {
                let b = body!(app, b);
                out(app.approvals.answer(id, &b))
            }
            (Some(id), Some("withdraw"), &Method::POST) => out(app.approvals.withdraw(id)),
            (Some(id), Some("notified"), &Method::POST) => {
                let b = body!(app, b);
                match app.approvals.notified(id, &b) {
                    Err(e) => http::bad(e),
                    Ok(_) => http::ok(&json!({ "ok": true })),
                }
            }
            _ => http::err("not found", 404),
        };
    }
    if let Some(id) = leases_path(&path) {
        return match (id, &method) {
            (None, &Method::GET) => http::ok(&json!({ "leases": app.approvals.active_leases() })),
            (None, &Method::POST) => {
                let b = body!(app, b);
                match app.approvals.set_leases(&b) {
                    Err(e) => http::bad(e),
                    Ok(r) => {
                        if r.changed {
                            app.push();
                        }
                        http::ok(&json!({ "revoke": r.revoke }))
                    }
                }
            }
            (Some(id), &Method::POST) => match app.approvals.revoke_lease(id) {
                Err(e) => http::bad(e),
                Ok(()) => {
                    app.push();
                    http::ok(&json!({ "ok": true }))
                }
            },
            _ => http::err("not found", 404),
        };
    }

    match route.as_str() {
        "GET /api/vault/phone" => http::found(app.approvals.phone_keys(), "no phone keys yet"),
        "GET /api/vault/trust" => http::found(app.approvals.trust(), "not enrolled yet"),
        "GET /api/vault/blob" => http::found(app.approvals.blob(q.get("path").unwrap_or("")), "no blob for this entry (export at the laptop)"),
        "POST /api/vault/phone" => {
            let b = body!(app, b);
            http::written(app.approvals.set_phone_keys(&b))
        }
        "POST /api/vault/trust" => {
            let b = body!(app, b);
            http::written(app.approvals.set_trust(&b))
        }
        "POST /api/vault/blobs" => {
            let b = body!(app, b);
            http::written(app.approvals.set_blobs(&b))
        }

        // Deviation: "no-cache" (revalidate) instead of TS "no-store"; the bundle is immutable.
        "GET /" | "GET /index.html" => {
            let root = app.dist.clone();
            blocking(move || crate::statics::serve_dist(&root, "index.html", "no-cache", gzip)).await
        }

        "GET /api/history" => {
            let target = q.get("session").unwrap_or("").to_string();
            let a = app.clone();
            blocking(move || {
                if let Some((node, session)) = perch_core::node::split_target(&a.paths, &target) {
                    return match perch_core::node::remote_op(&a.paths, &node, "history", None, &[&session]) {
                        Ok(v) => http::ok(&json!({ "text": v.get("text").cloned().unwrap_or(Value::Null) })),
                        Err(e) => http::bad(e),
                    };
                }
                match crate::term::history(&target, 3000) {
                    Some(text) => http::ok(&json!({ "text": text })),
                    None => http::bad("no such session"),
                }
            })
            .await
        }

        "GET /api/agent" => {
            let name = q.get("name").unwrap_or("");
            if !is_valid_name(name) {
                return http::bad("bad name");
            }
            let brief = std::fs::read_to_string(app.paths.brief(name)).unwrap_or_default();
            http::ok(&json!({ "brief": brief }))
        }

        // The node installer, with the boss's public node key filled in. Only over HTTPS (ours or
        // the tailscale serve address), so nobody can swap the key on the way.
        "GET /node.sh" => {
            let host = http::header_str(&headers, "host").unwrap_or("");
            let via_serve = app
                .cfg
                .public_url
                .as_deref()
                .is_some_and(|u| u.starts_with("https://") && http::origin_host(u.trim_end_matches('/')).as_deref() == Some(host));
            if !conn.https && !via_serve {
                let base = app.secure_url().map(|u| u.trim_end_matches('/').to_string()).unwrap_or_else(|| "https://<this machine>.<tailnet>.ts.net:4320".into());
                return http::text(403, format!("node.sh is only served over HTTPS: {base}/node.sh\n"));
            }
            let (a, from) = (app.clone(), app.cfg.node_from.clone());
            match blocking(move || crate::nodes::node_script(&a.paths, &from)).await {
                Ok(script) => axum::http::Response::builder()
                    .header("content-type", "text/x-shellscript; charset=utf-8")
                    .header("cache-control", "no-store")
                    .body(Body::from(script))
                    .unwrap(),
                Err(e) => http::err(e, 500),
            }
        }

        "GET /api/usage" => http::ok(&json!({ "usage": app.usage.usage() })),
        "POST /api/usage/refresh" => http::ok(&json!({ "usage": app.usage.refresh_usage().await })),
        "GET /api/state" => {
            let a = app.clone();
            let bytes = blocking(move || serde_json::to_vec(&snapshot::state(&a)).unwrap_or_else(|_| b"{}".to_vec())).await;
            axum::http::Response::builder()
                .header("content-type", "application/json;charset=utf-8")
                .header("cache-control", "no-store")
                .body(Body::from(bytes))
                .unwrap()
        }

        // The phone app's notification stream and its own builds.
        "GET /api/push" => crate::notify::push_stream(app.notifier.clone(), &headers, q.get("since"), app.cfg.push_heartbeat, app.shutdown.subscribe()),
        "POST /api/app/install" => {
            let b = body!(app, b);
            match app.notifier.app_install(&b) {
                Err(e) => http::bad(e),
                Ok(()) => {
                    app.push();
                    http::ok(&json!({ "ok": true }))
                }
            }
        }
        "GET /app/version" => crate::notify::app_version(&app.paths),
        "GET /app/perch.apk" => crate::notify::app_apk(&app.paths),

        "GET /api/events" => events(app, gzip).await,
        "GET /api/archive" => {
            let a = app.clone();
            http::ok(&blocking(move || crate::stream::archive(&snapshot::state(&a))).await)
        }

        "GET /api/schedules" => {
            let a = app.clone();
            let all = q.get("all").is_some_and(|v| v == "1" || v == "true");
            blocking(move || {
                let entries = if all {
                    perch_core::schedule::list_entries(&a.paths, true)
                } else {
                    perch_core::schedule::list_for_dashboard(&a.paths, now_ms())
                };
                http::ok(&json!({ "schedules": entries }))
            })
            .await
        }

        "POST /api/schedules/cancel" => {
            let b = body!(app, b);
            let id = s(&b, "id").unwrap_or("").trim().to_string();
            if id.is_empty() {
                return http::bad("missing schedule id");
            }
            let a = app.clone();
            blocking(move || match perch_core::schedule::remove_entry(&a.paths, &id, None) {
                Ok(removed) => {
                    let worker = (removed.target != BOSS).then(|| removed.target.clone());
                    chat(
                        &a.paths,
                        "act",
                        format!("{} cancelled schedule {} ({})", user_name(&load_settings(&a.paths)), removed.id, removed.target),
                        worker,
                    );
                    a.push();
                    http::ok(&json!({ "ok": true, "removed": removed.id }))
                }
                Err(e) => http::bad(e),
            })
            .await
        }

        "POST /api/schedules/run" => {
            let b = body!(app, b);
            let id = s(&b, "id").unwrap_or("").trim().to_string();
            if id.is_empty() {
                return http::bad("missing schedule id");
            }
            let a = app.clone();
            blocking(move || match perch_core::schedule::run_now(&a.paths, &id, true, now_ms()) {
                Ok(ev) => {
                    let worker = (ev.target != BOSS).then(|| ev.target.clone());
                    chat(
                        &a.paths,
                        "act",
                        format!(
                            "{} ran schedule {} ({}): {}",
                            user_name(&load_settings(&a.paths)),
                            ev.entry_id,
                            ev.target,
                            ev.result.detail
                        ),
                        worker,
                    );
                    a.push();
                    http::ok(&json!({
                        "ok": ev.result.ok,
                        "detail": ev.result.detail,
                        "skipped": ev.result.skipped,
                    }))
                }
                Err(e) => http::bad(e),
            })
            .await
        }

        "POST /api/reviews/reviewed" | "POST /api/reviews/comment" => {
            let b = body!(app, b);
            let id = s(&b, "id").unwrap_or("").to_string();
            let index = b.get("index").and_then(Value::as_i64).filter(|_| b.get("index").is_some_and(|i| i.is_i64() || i.is_u64()));
            if !store::is_valid_review_id(&id) || !index.is_some_and(perch_core::reviews::valid_review_file) {
                return http::bad("Invalid review file.");
            }
            let index = index.unwrap() as usize;
            let reviewed = route.ends_with("/reviewed");
            let a = app.clone();
            let res = blocking(move || -> Result<(), Resp> {
                if reviewed {
                    perch_core::review_feedback::mark_without_feedback(&a.paths, &id, index).map_err(|e| http::err(&e.message, e.status))?;
                    return Ok(());
                }
                let comment = s(&b, "text").map(str::trim).unwrap_or("").to_string();
                if comment.is_empty() || comment.encode_utf16().count() > perch_types::REVIEW_COMMENT_MAX {
                    return Err(http::bad(format!("Enter a comment of 1–{} characters.", perch_types::REVIEW_COMMENT_MAX)));
                }
                let r = perch_core::review_feedback::queue_review_feedback(&a.paths, &id, index, &comment).map_err(|e| http::err(&e.message, e.status))?;
                if r.fresh {
                    let rc = &r.receipt;
                    let worker_tag = r.delivered_direct.then(|| rc.source.clone());
                    chat(&a.paths, "user", format!("Review feedback · {} · {}\n\n{comment}", rc.title, rc.file_name), worker_tag);
                    if r.resumed {
                        chat(&a.paths, "act", format!("resumed {} for review feedback", rc.source), Some(rc.source.clone()));
                    }
                    if r.delivered_direct {
                        let note = match &r.offline_node {
                            Some(node) => format!("queued review feedback for {} (node {node} offline)", rc.source),
                            None => format!("delivered review feedback directly to {} ({})", rc.source, rc.file_name),
                        };
                        chat(&a.paths, "act", note, Some(rc.source.clone()));
                    }
                    a.dictation.link_dictation(
                        &take_ids(b.get("takeIds")),
                        &comment,
                        perch_stt::Destination::Review { review_id: id.clone(), file_index: index, source: rc.source.clone() },
                    );
                }
                Ok(())
            })
            .await;
            if let Err(r) = res {
                return r;
            }
            app.push();
            http::ok(&json!({ "ok": true }))
        }

        "POST /api/upload" => crate::files::upload(&app.paths, app.cfg.upload_max, q.get("name"), &headers, b).await,

        // {text, images?: [{mimeType, data (base64)}], files?: [names from /api/upload]}
        "POST /api/chat" => {
            let b = body!(app, b);
            let a = app.clone();
            blocking(move || post_chat(&a, &b)).await
        }

        "POST /api/tap" => {
            let b = body!(app, b);
            let worker = s(&b, "worker").unwrap_or("").to_string();
            if !is_valid_name(&worker) || live_status(&app.paths, &worker).is_none() {
                return http::bad("unknown worker");
            }
            chat(&app.paths, "user", format!("How is {worker} doing?"), Some(worker.clone()));
            let mut m = Msg::new("user", MsgKind::Tap, String::new());
            m.worker = Some(worker);
            let _ = send_msg(&app.paths, BOSS, m);
            app.push();
            http::ok(&json!({ "ok": true, "ts": now_ms() }))
        }

        "POST /api/answer" => {
            let b = body!(app, b);
            let id = match b.get("id") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => "undefined".into(),
            };
            let qn: Option<Question> = if is_valid_question_id(&id) { read_json(&app.paths.question(&id)) } else { None };
            let Some(qn) = qn.filter(|qn| b.get("id").and_then(Value::as_str) == Some(qn.id.as_str()) && qn.answered.is_none()) else {
                return http::bad("no open question with that id");
            };
            let Some(text) = s(&b, "text").map(str::trim).filter(|t| !t.is_empty()) else {
                return http::bad("empty answer");
            };
            let mut done = qn.clone();
            done.answered = Some(QuestionAnswer { ts: now_ms(), text: text.to_string(), how: Some("button".into()) });
            let _ = write_json(&app.paths.question(&qn.id), &done);
            let _ = append_chat(&app.paths, ChatLine { ref_id: Some(qn.id.clone()), ..chat_line("user", text.into(), qn.worker.clone()) });
            let mut m = Msg::new("user", MsgKind::UserAnswer, format!("{text}\n(Your question was: {})", qn.question));
            m.ref_id = Some(qn.id.clone());
            m.worker = qn.worker.clone();
            let _ = send_msg(&app.paths, BOSS, m);
            app.dictation.link_dictation(&take_ids(b.get("takeIds")), text, perch_stt::Destination::Answer { question_id: qn.id.clone(), worker: qn.worker.clone() });
            app.push();
            http::ok(&json!({ "ok": true }))
        }

        "GET /api/settings" => {
            let a = app.clone();
            blocking(move || {
                http::ok(&json!({
                    "settings": load_settings(&a.paths),
                    "accountName": store::account_name(),
                    "hostname": perch_core::dead::hostname(),
                    "models": snapshot::models(&a),
                }))
            })
            .await
        }

        "POST /api/settings" => {
            let b = body!(app, b);
            post_settings(&app, &b)
        }

        // {pid, name}: adopt a pi that has perch loaded (dormant).
        // {session, name}: a pi without perch: type /reload into it if that is safe, adopt when it shows up.
        "POST /api/adopt" => {
            let b = body!(app, b);
            let a = app.clone();
            blocking(move || post_adopt(&a, &b)).await
        }

        "POST /api/recover" => {
            let b = body!(app, b);
            let a = app.clone();
            blocking(move || {
                let str_or = |k: &str| match b.get(k) {
                    None => Ok(None),
                    Some(Value::String(s)) => Ok(Some(s.clone())),
                    Some(_) => Err(()),
                };
                if str_or("thinking").is_err() {
                    return http::bad("Invalid thinking level");
                }
                if str_or("info").is_err() {
                    return http::bad("Additional information: at most 8000 characters");
                }
                let target = match b.get("target") {
                    None => BOSS.to_string(),
                    Some(v) => v.as_str().unwrap_or("").to_string(),
                };
                let input = perch_core::recovery::StartRecoveryInput {
                    target,
                    model: s(&b, "model").unwrap_or("").to_string(),
                    thinking: str_or("thinking").unwrap(),
                    info: str_or("info").unwrap(),
                };
                match perch_core::recovery::start_recovery(&a.paths, input, &snapshot::models(&a)) {
                    Ok(r) => {
                        a.push();
                        http::ok(&json!({ "ok": true, "recovery": r }))
                    }
                    Err(e) => http::bad(e),
                }
            })
            .await
        }

        "POST /api/resume" => {
            let b = body!(app, b);
            let name = s(&b, "name").unwrap_or("").to_string();
            if !is_valid_name(&name) {
                return http::bad("unknown agent");
            }
            let a = app.clone();
            blocking(move || {
                let r = perch_core::launch::resume(&a.paths, &name);
                if !r.ok {
                    return http::bad(r.error.unwrap_or_else(|| "could not resume".into()));
                }
                chat(&a.paths, "act", format!("{} resumed {name}", user_name(&load_settings(&a.paths))), Some(name.clone()));
                a.push();
                http::ok(&json!({ "ok": true, "session": r.session }))
            })
            .await
        }

        "POST /api/boss/start" => {
            let a = app.clone();
            blocking(move || {
                let b = read_status(&a.paths, BOSS);
                if let Some(b) = &b
                    && perch_core::fs_util::is_running(b.pid, b.started)
                {
                    return http::ok(&json!({ "ok": true, "already": true }));
                }
                if b.is_some() {
                    let r = perch_core::launch::resume(&a.paths, BOSS);
                    return if r.ok { http::ok(&json!({ "ok": true })) } else { http::bad(r.error.unwrap_or_else(|| "could not resume the boss".into())) };
                }
                if perch_core::tmux::has_session(BOSS) {
                    return http::bad("a tmux session named boss exists but runs no perch boss");
                }
                let st = load_settings(&a.paths);
                let r = perch_core::launch::launch(
                    &a.paths,
                    &perch_core::launch::LaunchOptions { name: BOSS.into(), role: Role::Boss, choice: st.boss.clone(), start_dir: "~".into(), prompt: None, session_file: None, identity: None, routine: false },
                );
                if r.ok { http::ok(&json!({ "ok": true })) } else { http::bad(r.error.unwrap_or_else(|| "could not start the boss".into())) }
            })
            .await
        }

        _ => http::not_found(),
    }
}

/// `/api/events`: the live snapshot at once, then a patch whenever something changed
/// (`stream.rs`), gzipped when the client takes it.
async fn events(app: Arc<App>, gzip: bool) -> Resp {
    let mut rx = app.pusher.tx.subscribe();
    let a = app.clone();
    let first = blocking(move || crate::stream::live(&snapshot::state(&a))).await;
    let mut stop = app.shutdown.subscribe();
    let body = crate::notify::async_stream(move |tx| async move {
        let mut enc = crate::stream::Encoder::new(gzip);
        let mut raw = b"retry: 2000\n".to_vec();
        raw.extend(crate::stream::frame("state", &first));
        if tx.send(enc.encode(raw)).await.is_err() {
            return;
        }
        let mut last = Arc::new(first);
        loop {
            let next = tokio::select! {
                f = rx.recv() => match f {
                    Ok(f) => f,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                },
                _ = stop.changed() => return,
            };
            let Some(p) = crate::stream::patch(&last, &next) else { continue };
            last = next;
            if tx.send(enc.encode(crate::stream::frame("patch", &p))).await.is_err() {
                return;
            }
        }
    });
    let mut r = crate::notify::sse_response(body);
    if gzip {
        let h = r.headers_mut();
        h.insert(axum::http::header::CONTENT_ENCODING, axum::http::HeaderValue::from_static("gzip"));
        h.insert(axum::http::header::VARY, axum::http::HeaderValue::from_static("Accept-Encoding"));
    }
    r
}

fn post_chat(app: &App, b: &Value) -> Resp {
    let t = s(b, "text").map(str::trim).unwrap_or("").to_string();
    let imgs = b.get("images").and_then(Value::as_array).cloned().unwrap_or_default();
    if imgs.len() > 8 {
        return http::bad("at most 8 images per message");
    }
    let mut bytes: Vec<(Vec<u8>, String)> = Vec::new();
    for i in &imgs {
        let mime = i.get("mimeType").and_then(Value::as_str).unwrap_or("");
        let data = i.get("data").and_then(Value::as_str);
        let decoded = match (image_ext_for_mime(mime), data) {
            (Some(_), Some(d)) => Some(lenient_b64(d)),
            _ => None,
        };
        match decoded {
            Some(d) if d.len() >= 16 && d.len() <= 12 << 20 => bytes.push((d, mime.to_string())),
            _ => return http::bad("images must be png, jpg, webp or gif, under 12 MB"),
        }
    }
    let (files, file_paths) = match crate::files::chat_files(&app.paths, b.get("files")) {
        Ok(x) => x,
        Err(e) => return http::bad(e),
    };
    if t.is_empty() && bytes.is_empty() && files.is_empty() {
        return http::bad("empty message");
    }
    let names: Vec<String> = bytes.iter().filter_map(|(d, m)| save_image(&app.paths, d, m).ok()).collect();
    let _ = append_chat(
        &app.paths,
        ChatLine {
            images: (!names.is_empty()).then(|| names.clone()),
            files: (!files.is_empty()).then(|| files.clone()),
            ..chat_line("user", t.clone(), None)
        },
    );
    let paths: Vec<String> = names.iter().map(|n| app.paths.media(n).to_string_lossy().into_owned()).collect();
    let none = if files.is_empty() { "(see the image)" } else { "(see the attached file)" };
    let text = format!("{}{}{}", if t.is_empty() { none } else { &t }, image_note(&paths), file_note(&file_paths));
    let mut m = Msg::new("user", MsgKind::User, text);
    m.images = Some(paths);
    m.files = (!file_paths.is_empty()).then_some(file_paths);
    let _ = send_msg(&app.paths, BOSS, m);
    let worker = s(b, "aboutWorker").filter(|w| is_valid_name(w) && t.starts_with(&format!("About {w}: "))).map(str::to_string);
    let dest = match worker {
        Some(w) => perch_stt::Destination::Worker { worker: w },
        None => perch_stt::Destination::Chat,
    };
    app.dictation.link_dictation(&take_ids(b.get("takeIds")), &t, dest);
    app.push();
    http::ok(&json!({ "ok": true }))
}

/// Node's `Buffer.from(s, "base64")`: lenient (ignores invalid characters, padding optional).
fn lenient_b64(s: &str) -> Vec<u8> {
    use base64::Engine;
    let clean: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_')).map(|c| match c {
        '-' => '+',
        '_' => '/',
        c => c,
    }).collect();
    let clean = if clean.len() % 4 == 1 { &clean[..clean.len() - 1] } else { &clean[..] };
    base64::engine::general_purpose::STANDARD_NO_PAD.decode(clean).unwrap_or_default()
}

const SETTING_KEYS: [&str; 6] = ["stt", "telemetry", "boss", "worker", "workerModels", "userName"];

fn post_settings(app: &App, b: &Value) -> Resp {
    let given = b.get("settings").and_then(Value::as_object).cloned().unwrap_or_default();
    let cur = load_settings(&app.paths);
    let mut next = serde_json::to_value(&cur).unwrap_or(json!({}));
    for (k, v) in given.iter().filter(|(k, _)| SETTING_KEYS.contains(&k.as_str())) {
        match k.as_str() {
            // File-only; a stale Settings tab must not re-enable recording.
            "stt" | "telemetry" => {}
            "boss" | "worker" => {
                if let Some(o) = v.as_object() {
                    for (kk, vv) in o {
                        next[k][kk] = vv.clone();
                    }
                }
            }
            _ => next[k] = v.clone(),
        }
    }
    let wm_ok = next.get("workerModels").and_then(Value::as_array).is_some_and(|wm| {
        wm.len() <= 30
            && wm.iter().all(|m| {
                let model = m.get("model").and_then(Value::as_str);
                let model_ok = model.is_some_and(|s| {
                    let Some((p, id)) = s.split_once('/') else { return false };
                    !p.is_empty() && !p.chars().any(char::is_whitespace) && !id.is_empty() && !id.chars().any(char::is_whitespace)
                });
                let th = m.get("thinking").and_then(Value::as_str);
                let th_ok = th.is_some_and(|t| t.is_empty() || store::LEVELS.contains(&t));
                let note_ok = match m.get("note") {
                    None => true,
                    Some(Value::String(n)) => n.encode_utf16().count() <= 1000,
                    _ => false,
                };
                model_ok && th_ok && note_ok
            })
    });
    if !wm_ok {
        return http::bad("worker models: each needs a provider/id, a thinking level (or empty) and a note of at most 1000 characters");
    }
    let wm: Vec<Value> = next["workerModels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let note = m.get("note").and_then(Value::as_str).map(|n| n.replace('\r', "").lines().map(|l| l.trim_end_matches([' ', '\t'])).collect::<Vec<_>>().join("\n").trim().to_string());
            let mut o = json!({ "model": m["model"].as_str().unwrap().trim(), "thinking": m["thinking"] });
            if let Some(n) = note.filter(|n| !n.is_empty()) {
                o["note"] = json!(n);
            }
            o
        })
        .collect();
    next["workerModels"] = Value::Array(wm);
    let name_ok = next.get("userName").and_then(Value::as_str).is_some_and(|n| n.encode_utf16().count() <= 40 && !n.contains(['[', ']', '\n', '\r']));
    if !name_ok {
        return http::bad("name: at most 40 characters, no brackets");
    }
    next["userName"] = json!(next["userName"].as_str().unwrap().trim());
    let Ok(settings) = serde_json::from_value::<perch_types::Settings>(next.clone()) else {
        return http::bad("settings: unexpected value");
    };
    if write_json(&app.paths.settings(), &settings).is_err() {
        return http::err("could not save settings", 500);
    }
    let _ = send_msg(&app.paths, BOSS, Msg::new("user", MsgKind::Settings, String::new()));
    app.push();
    http::ok(&json!({ "ok": true, "settings": settings }))
}

fn check_adopt_name(app: &App, name: Option<&str>) -> Option<String> {
    let Some(name) = name.filter(|n| is_valid_name(n) && *n != BOSS) else {
        return Some("name: lowercase letters, digits and dashes".into());
    };
    let existing = live_status(&app.paths, name)?;
    (existing.state != State::Stopped && existing.state != State::Dead).then(|| format!("a worker named {name} is running"))
}

pub fn adopt(app: &App, who: &perch_types::Presence, name: &str) {
    let _ = write_json(&app.paths.adopt(who.pid), &json!({ "name": name }));
    let session = who.tmux.as_deref().unwrap_or("undefined");
    chat(&app.paths, "act", format!("adopted tmux session {session} as {name}"), Some(name.into()));
    let mut m = Msg::new("user", MsgKind::Adopted, format!("{} adopted the running pi in tmux session {session} ({}).", user_name(&load_settings(&app.paths)), who.cwd));
    m.worker = Some(name.into());
    let _ = send_msg(&app.paths, BOSS, m);
}

fn post_adopt(app: &App, b: &Value) -> Resp {
    let name = s(b, "name");
    if let Some(e) = check_adopt_name(app, name) {
        return http::bad(e);
    }
    let name = name.unwrap().to_string();
    let present = presences(&app.paths);
    let pid = b.get("pid").filter(|p| !p.is_null());
    let session = s(b, "session");
    let who = match pid {
        Some(p) => {
            let n = match p {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse().ok(),
                _ => None,
            };
            present.iter().find(|x| n == Some(x.pid as f64))
        }
        None => present.iter().find(|x| x.tmux.is_some() && x.tmux.as_deref() == session),
    };
    if let Some(who) = who {
        adopt(app, who, &name);
        app.push();
        return http::ok(&json!({ "ok": true, "adopted": who.tmux }));
    }
    if pid.is_some() {
        return http::bad("that pi session is gone or was already adopted");
    }
    let Some(session) = session.filter(|s| perch_core::tmux::has_session(s)) else {
        return http::bad("no such tmux session");
    };
    let r = perch_core::adopt::reload_pi(session);
    if !r.ok {
        return http::bad(format!("Did not touch it: {}.", r.why.unwrap_or_default()));
    }
    app.pending_adopts.lock().unwrap().insert(session.to_string(), PendingAdopt { name, since: now_ms(), error: None });
    app.push();
    http::ok(&json!({ "ok": true, "reloading": session }))
}

/// `/api/reviews/<32 hex>/<0-5>`.
fn review_path(path: &str) -> Option<(&str, usize)> {
    let rest = path.strip_prefix("/api/reviews/")?;
    let (id, idx) = rest.split_once('/')?;
    if id.len() != 32 || !id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    match idx.as_bytes() {
        [d @ b'0'..=b'5'] => Some((id, (d - b'0') as usize)),
        _ => None,
    }
}

/// `^/api/approvals(?:/([^/]+)(?:/(answer|withdraw|notified))?)?$`
fn approvals_path(path: &str) -> Option<(Option<&str>, Option<&str>)> {
    let rest = path.strip_prefix("/api/approvals")?;
    if rest.is_empty() {
        return Some((None, None));
    }
    let rest = rest.strip_prefix('/')?;
    let mut it = rest.splitn(2, '/');
    let id = it.next().filter(|s| !s.is_empty())?;
    match it.next() {
        None => Some((Some(id), None)),
        Some(a @ ("answer" | "withdraw" | "notified")) => Some((Some(id), Some(a))),
        Some(_) => None,
    }
}

/// `^/api/leases(?:/([^/]+)/revoke)?$`
fn leases_path(path: &str) -> Option<Option<&str>> {
    let rest = path.strip_prefix("/api/leases")?;
    if rest.is_empty() {
        return Some(None);
    }
    let id = rest.strip_prefix('/')?.strip_suffix("/revoke")?;
    (!id.is_empty() && !id.contains('/')).then_some(Some(id))
}

/// Root-level files of the bundle: TS served sw.js, the manifest and the icons; the Rust bundle
/// adds `pcm-worklet.js` and `boot.js` at the root (deviation: any `/<name>.<ext>` that exists
/// in dist, other than index.html, is served, never a subdirectory).
fn root_static(path: &str) -> Option<&'static str> {
    let name = path.strip_prefix('/')?;
    if name.is_empty() || name.contains('/') || name == "index.html" || name.starts_with('.') {
        return None;
    }
    if matches!(name, "icon.svg" | "icon-192.png" | "icon-512.png" | "icon-maskable-512.png" | "apple-touch-icon.png") {
        return Some("public, max-age=3600");
    }
    let ext = name.rsplit_once('.')?.1;
    matches!(ext, "js" | "webmanifest" | "css" | "wasm" | "png" | "svg" | "ico" | "json" | "txt").then_some("no-cache")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(review_path("/api/reviews/0123456789abcdef0123456789abcdef/3"), Some(("0123456789abcdef0123456789abcdef", 3)));
        assert_eq!(review_path("/api/reviews/0123456789abcdef0123456789abcdef/6"), None);
        assert_eq!(review_path("/api/reviews/comment"), None);
        assert_eq!(approvals_path("/api/approvals"), Some((None, None)));
        assert_eq!(approvals_path("/api/approvals/x"), Some((Some("x"), None)));
        assert_eq!(approvals_path("/api/approvals/x/answer"), Some((Some("x"), Some("answer"))));
        assert_eq!(approvals_path("/api/approvals/x/nope"), None);
        assert_eq!(approvals_path("/api/approvalsx"), None);
        assert_eq!(leases_path("/api/leases"), Some(None));
        assert_eq!(leases_path("/api/leases/a/revoke"), Some(Some("a")));
        assert_eq!(leases_path("/api/leases/a"), None);
        assert_eq!(root_static("/sw.js"), Some("no-cache"));
        assert_eq!(root_static("/icon-192.png"), Some("public, max-age=3600"));
        assert_eq!(root_static("/index.html"), None);
        assert_eq!(root_static("/a/b.js"), None);
    }

    #[test]
    fn b64_like_node() {
        assert_eq!(lenient_b64("aGVsbG8="), b"hello");
        assert_eq!(lenient_b64("aGVsbG8"), b"hello");
        assert_eq!(lenient_b64("aGV sbG8=\n"), b"hello");
    }
}

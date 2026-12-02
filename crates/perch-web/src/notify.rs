//! Phone notifications (`web/notify.ts`): the event log `notify.jsonl` (ids rising, kept 24 h),
//! the diff that feeds it, the `/api/push` SSE stream for the Android app, the apps seen on it
//! (`apps.json`, `app-installs.jsonl`) and the published app build (`app-dist/`).

use crate::http::{self, Resp};
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Response};
use perch_core::fs_util::{append_jsonl, iso_ms, now_ms, read_json, read_jsonl, write_json};
use perch_core::paths::Paths;
use perch_core::store::{is_valid_question_id, list_agents, live_status, open_questions};
use perch_types::{ChatLine, NotifyEvent, NotifyKind, PhoneAppView, State, BOSS};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

const KEEP_MS: u64 = 24 * 3_600_000;

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() > n {
        let mut t: String = s.chars().take(n - 1).collect();
        t.push('…');
        t
    } else {
        s.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppUpdate {
    pub to: String,
    pub how: String,
    pub steps: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    pub at: u64,
}

/// One phone app as kept in apps.json (TS `AppSeen`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppSeen {
    pub device: String,
    #[serde(default)]
    pub code: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub connected: i64,
    #[serde(default)]
    pub seen: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<AppUpdate>,
}

struct Seen {
    questions: HashSet<String>,
    chat_ts: u64,
    states: HashMap<String, State>,
    /// Last terminal `(state, updated)` notified per worker so Offline <-> Done or
    /// stale Stopped <-> Dead flaps cannot re-emit identical notifications.
    notified_worker: HashMap<String, (State, u64)>,
}

struct Inner {
    last_id: u64,
    log: Vec<NotifyEvent>,
    seen: Option<Seen>,
    apps: Option<BTreeMap<String, AppSeen>>,
}

pub struct Notifier {
    paths: Paths,
    inner: Mutex<Inner>,
    pub tx: broadcast::Sender<NotifyEvent>,
}

fn frame(e: &NotifyEvent) -> Bytes {
    Bytes::from(format!("id: {}\nevent: notify\ndata: {}\n\n", e.id, serde_json::to_string(e).unwrap_or_default()))
}

impl Notifier {
    pub fn new(paths: Paths) -> Self {
        let (tx, _) = broadcast::channel(256);
        let n = Self { paths, inner: Mutex::new(Inner { last_id: 0, log: Vec::new(), seen: None, apps: None }), tx };
        n.load();
        n
    }

    /// Read the log, drop events older than 24 h (rewrites the file when it shrank).
    pub fn load(&self) {
        let all: Vec<NotifyEvent> = read_jsonl(&self.paths.notify_log(), None);
        let cut = now_ms().saturating_sub(KEEP_MS);
        let log: Vec<NotifyEvent> = all.iter().filter(|e| e.at >= cut).cloned().collect();
        let mut st = self.inner.lock().unwrap();
        st.last_id = st.last_id.max(all.iter().map(|e| e.id).max().unwrap_or(0));
        if log.len() < all.len() {
            let tmp = self.paths.notify_log().with_extension("jsonl.tmp");
            let text: String = log.iter().map(|e| format!("{}\n", serde_json::to_string(e).unwrap_or_default())).collect();
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, self.paths.notify_log());
            }
        }
        st.log = log;
    }

    pub fn last_id(&self) -> u64 {
        self.inner.lock().unwrap().last_id
    }

    pub fn emit(&self, kind: NotifyKind, tag: String, title: String, body: String, link: Option<String>, worker: Option<String>) -> NotifyEvent {
        let mut st = self.inner.lock().unwrap();
        st.last_id += 1;
        let ev = NotifyEvent { id: st.last_id, at: now_ms(), kind, tag, title, body, link, worker };
        let _ = append_jsonl(&self.paths.notify_log(), &ev);
        st.log.push(ev.clone());
        drop(st);
        let _ = self.tx.send(ev.clone());
        ev
    }

    fn question_event(&self, id: &str, worker: Option<&str>, question: &str) {
        self.emit(
            NotifyKind::Question,
            format!("q:{id}"),
            match worker {
                Some(w) => format!("Question · {w}"),
                None => "Question from the boss".into(),
            },
            clip(question, 180),
            Some("/#/boss".into()),
            worker.map(str::to_string),
        );
    }

    /// Compare with the last look and emit what changed (`checkNotify()`). The first look after
    /// a start only records the state, except open questions with no event in the log yet.
    pub fn check(&self) {
        let p = &self.paths;
        let mut states = HashMap::new();
        let mut statuses = HashMap::new();
        for n in list_agents(p) {
            if n == BOSS {
                continue;
            }
            if let Some(s) = live_status(p, &n) {
                states.insert(n.clone(), s.state);
                statuses.insert(n, s);
            }
        }
        let questions = open_questions(p);
        let chat: Vec<ChatLine> = read_jsonl(&p.chat(), Some(50));
        let newest = chat.last().map_or(0, |c| c.ts);
        let prev = self.inner.lock().unwrap().seen.take();
        let Some(prev) = prev else {
            let logged: HashSet<String> = self.inner.lock().unwrap().log.iter().map(|e| e.tag.clone()).collect();
            for q in &questions {
                if !logged.contains(&format!("q:{}", q.id)) {
                    self.question_event(&q.id, q.worker.as_deref(), &q.question);
                }
            }
            let notified_worker = statuses
                .iter()
                .filter(|(_, s)| matches!(s.state, State::Done | State::Dead))
                .map(|(n, s)| (n.clone(), (s.state, s.updated)))
                .collect();
            self.inner.lock().unwrap().seen = Some(Seen {
                questions: questions.iter().map(|q| q.id.clone()).collect(),
                chat_ts: newest,
                states,
                notified_worker,
            });
            return;
        };
        let mut notified_worker = prev.notified_worker;
        let open: HashSet<String> = questions.iter().map(|q| q.id.clone()).collect();
        for q in &questions {
            if !prev.questions.contains(&q.id) {
                self.question_event(&q.id, q.worker.as_deref(), &q.question);
            }
        }
        for id in &prev.questions {
            if !open.contains(id) {
                self.emit(NotifyKind::Closed, format!("q:{id}"), String::new(), String::new(), None, None);
            }
        }
        for line in &chat {
            if line.ts <= prev.chat_ts {
                continue;
            }
            if line.from == "boss" && !line.text.trim().is_empty() {
                // `ask_user` writes both `questions/<id>.json` and a boss chat line with `ref: <id>`;
                // skip the boss notification so the user does not get a duplicate alongside `question`.
                if let Some(ref qid) = line.ref_id
                    && (open.contains(qid)
                        || prev.questions.contains(qid)
                        || (is_valid_question_id(qid) && p.question(qid).exists()))
                {
                    continue;
                }
                self.emit(NotifyKind::Boss, format!("chat:{}", line.ts), "perch boss".into(), clip(line.text.trim(), 180), Some("/#/boss".into()), None);
            }
        }
        for (name, state) in &states {
            let Some(was) = prev.states.get(name) else { continue };
            if was == state {
                continue;
            }
            let s = statuses.get(name);
            let updated = s.map_or(0, |s| s.updated);
            match state {
                State::Done => {
                    if notified_worker.get(name) == Some(&(State::Done, updated)) {
                        continue;
                    }
                    notified_worker.insert(name.clone(), (State::Done, updated));
                    self.emit(NotifyKind::Finished, format!("w:{name}"), format!("{name} finished"), clip(s.map_or("", |s| s.headline.as_str()), 180), Some("/#/overview".into()), Some(name.clone()));
                }
                State::Dead => {
                    // A stopped worker cannot legitimately die without running again first.
                    if *was == State::Stopped || notified_worker.get(name) == Some(&(State::Dead, updated)) {
                        continue;
                    }
                    notified_worker.insert(name.clone(), (State::Dead, updated));
                    let body = s.map(|s| s.error.clone().filter(|e| !e.is_empty()).unwrap_or_else(|| s.headline.clone())).unwrap_or_default();
                    self.emit(NotifyKind::Dead, format!("w:{name}"), format!("{name} died"), clip(&body, 180), Some("/#/overview".into()), Some(name.clone()));
                }
                _ => {}
            }
        }
        notified_worker.retain(|n, _| states.contains_key(n));
        self.inner.lock().unwrap().seen = Some(Seen {
            questions: open,
            chat_ts: prev.chat_ts.max(newest),
            states,
            notified_worker,
        });
    }

    fn with_apps<R>(&self, f: impl FnOnce(&mut BTreeMap<String, AppSeen>) -> R) -> R {
        let mut st = self.inner.lock().unwrap();
        if st.apps.is_none() {
            let mut a: BTreeMap<String, AppSeen> = read_json(&self.paths.apps()).unwrap_or_default();
            for v in a.values_mut() {
                v.connected = 0;
            }
            st.apps = Some(a);
        }
        f(st.apps.as_mut().unwrap())
    }

    fn entry<'a>(apps: &'a mut BTreeMap<String, AppSeen>, device: &str) -> &'a mut AppSeen {
        apps.entry(device.to_string()).or_insert_with(|| AppSeen { device: device.to_string(), code: 0, version: String::new(), connected: 0, seen: 0, update: None })
    }

    /// `appSeen()`: the push stream's `X-Perch-App: <code>;<version>;<device>` header.
    pub fn app_seen(&self, header: Option<&str>, delta: i64) {
        let Some(header) = header else { return };
        let parts: Vec<&str> = header.split(';').map(str::trim).collect();
        let code: f64 = parts.first().and_then(|c| c.parse().ok()).unwrap_or(0.0);
        if header.is_empty() || code == 0.0 || !code.is_finite() {
            return;
        }
        let device: String = parts.get(2..).map(|r| r.join(" ")).unwrap_or_default().chars().take(80).collect();
        let device = if device.is_empty() { "phone".to_string() } else { device };
        let version: String = parts.get(1).copied().unwrap_or("").chars().take(40).collect();
        self.with_apps(|apps| {
            let e = Self::entry(apps, &device);
            // A stream that closes names the build that opened it: after a self-update the old
            // process's stream often closes after the new one connected, so only a connect may set
            // the build (TS overwrote it, showing the old version until the next reconnect).
            if delta > 0 {
                e.code = code as u32;
                e.version = version;
            }
            e.connected = (e.connected + delta).max(0);
            e.seen = now_ms();
            let _ = write_json(&self.paths.apps(), apps);
        });
    }

    /// `appInstall()`: one update step from an app (`POST /api/app/install`).
    pub fn app_install(&self, b: &serde_json::Value) -> Result<(), String> {
        let s = |k: &str, n: usize| -> String { b.get(k).and_then(|v| v.as_str()).map(|v| v.chars().take(n).collect()).unwrap_or_default() };
        let step = s("step", 20);
        if !matches!(step.as_str(), "no-permission" | "committed" | "user-action" | "installed" | "failed" | "running") {
            return Err("unknown step".into());
        }
        let device = Some(s("device", 80)).filter(|d| !d.is_empty()).unwrap_or_else(|| "phone".into());
        let code = js_number(b.get("code"));
        let (version, to, how, msg) = (s("version", 40), s("to", 40), s("how", 10), s("msg", 200));
        let at = iso_ms(now_ms());
        let _ = append_jsonl(
            &self.paths.app_installs(),
            &serde_json::json!({ "at": at, "device": device, "step": step, "code": code, "version": version, "to": to, "how": how, "msg": msg }),
        );
        self.with_apps(|apps| {
            let e = Self::entry(apps, &device);
            // "running" belongs to the update it finishes; any other step for a new target starts a new record.
            let target = if step == "running" || to.is_empty() { version.clone() } else { to.clone() };
            if step == "running" && msg == "first start" {
                e.code = code as u32;
                e.version = version.clone();
                e.seen = now_ms();
                let _ = write_json(&self.paths.apps(), apps);
                return;
            }
            let renew = match &e.update {
                None => true,
                Some(u) => u.to != target && step != "running",
            };
            if renew {
                e.update = Some(AppUpdate { to: target, how: how.clone(), steps: vec![], msg: None, at: now_ms() });
            }
            let u = e.update.as_mut().unwrap();
            u.steps.push(step.clone());
            if u.steps.len() > 8 {
                let drop = u.steps.len() - 8;
                u.steps.drain(..drop);
            }
            u.at = now_ms();
            if !msg.is_empty() && step != "running" {
                u.msg = Some(msg.clone());
            }
            if step == "running" {
                e.code = code as u32;
                e.version = version.clone();
                e.seen = now_ms();
            }
            let _ = write_json(&self.paths.apps(), apps);
        });
        Ok(())
    }

    /// `appsState()`: each app with the published build; not heard from in two weeks: dropped.
    pub fn apps_state(&self) -> Vec<PhoneAppView> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct V {
            version_code: Option<u32>,
            version_name: Option<String>,
        }
        let v: Option<V> = read_json(&self.paths.app_dist().join("version.json"));
        let now = now_ms();
        self.with_apps(|apps| {
            apps.values()
                .filter(|a| a.connected > 0 || now.saturating_sub(a.seen) < 14 * 86_400_000)
                .map(|a| PhoneAppView {
                    device: a.device.clone(),
                    code: Some(a.code),
                    version: Some(a.version.clone()),
                    seen: a.seen,
                    connected: a.connected,
                    latest: v.as_ref().and_then(|v| v.version_code),
                    latest_name: v.as_ref().and_then(|v| v.version_name.clone()),
                    update: a.update.as_ref().and_then(|u| serde_json::to_value(u).ok()),
                })
                .collect()
        })
    }

    pub fn backlog(&self, since: Option<f64>) -> Vec<NotifyEvent> {
        let Some(since) = since else { return vec![] };
        self.inner.lock().unwrap().log.iter().filter(|e| (e.id as f64) > since).cloned().collect()
    }
}

fn js_number(v: Option<&serde_json::Value>) -> f64 {
    let n = match v {
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(serde_json::Value::Bool(b)) => *b as u8 as f64,
        _ => 0.0,
    };
    if n.is_finite() { n } else { 0.0 }
}

/// Decrements the app's connection count when the stream goes away (`left()`).
struct Left {
    n: Arc<Notifier>,
    app: Option<String>,
}
impl Drop for Left {
    fn drop(&mut self) {
        self.n.app_seen(self.app.as_deref(), -1);
    }
}

/// `GET /api/push`: replays events after Last-Event-ID (or ?since=), then streams live ones,
/// with a comment line every `heartbeat`.
pub fn push_stream(n: Arc<Notifier>, headers: &HeaderMap, since_q: Option<&str>, heartbeat: Duration, mut stop: tokio::sync::watch::Receiver<bool>) -> Resp {
    let app = http::header_str(headers, "x-perch-app").map(str::to_string);
    n.app_seen(app.as_deref(), 1);
    let left = Left { n: n.clone(), app };
    let raw = http::header_str(headers, "last-event-id").or(since_q);
    // Number(x): an empty or non-numeric string is NaN (or 0 for ""), so no backlog.
    let since = raw.and_then(|s| {
        let t = s.trim();
        if t.is_empty() { Some(0.0) } else { t.parse::<f64>().ok() }
    }).filter(|v| v.is_finite());
    // Subscribe before taking the backlog so nothing falls between the two.
    let mut rx = n.tx.subscribe();
    let mut first = format!("retry: 5000\nevent: hello\ndata: {}\n\n", serde_json::json!({ "last": n.last_id() })).into_bytes();
    let backlog = n.backlog(since);
    let mut last_sent = 0u64;
    for e in &backlog {
        first.extend_from_slice(&frame(e));
        last_sent = e.id;
    }
    let stream = async_stream(move |tx| async move {
        let _left = left;
        if tx.send(Bytes::from(first)).await.is_err() {
            return;
        }
        let mut hb = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
        loop {
            let out = tokio::select! {
                ev = rx.recv() => match ev {
                    Ok(e) if e.id > last_sent => { last_sent = e.id; frame(&e) }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                },
                _ = hb.tick() => Bytes::from_static(b": hb\n\n"),
                _ = stop.changed() => return,
            };
            if tx.send(out).await.is_err() {
                return;
            }
        }
    });
    sse_response(stream)
}

/// A body fed by a producer task; the task ends when the client goes away (send fails).
pub fn async_stream<F, Fut>(f: F) -> Body
where
    F: FnOnce(tokio::sync::mpsc::Sender<Bytes>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(8);
    tokio::spawn(f(tx));
    let s = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|b| (Ok::<_, std::convert::Infallible>(b), rx)) });
    Body::from_stream(s)
}

pub fn sse_response(body: Body) -> Resp {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONNECTION, "keep-alive")
        .body(body)
        .unwrap()
}

/// `GET /app/version`.
pub fn app_version(paths: &Paths) -> Resp {
    match std::fs::read_to_string(paths.app_dist().join("version.json")).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
        Some(v) => http::ok(&v),
        None => http::err("no app build published", 404),
    }
}

/// `GET /app/perch.apk`.
pub fn app_apk(paths: &Paths) -> Resp {
    let f = paths.app_dist().join("perch.apk");
    let Ok(file) = crate::statics::open_regular(&f) else {
        return http::text(404, "no app build published");
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Response::builder()
        .header(header::CONTENT_TYPE, "application/vnd.android.package-archive")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CONTENT_DISPOSITION, "attachment; filename=\"perch.apk\"")
        .header(header::CACHE_CONTROL, "no-store")
        .body(crate::statics::file_body(file, 0, len))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates() {
        assert_eq!(iso_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_ms(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
    }

    #[test]
    fn old_stream_closing_after_an_update_keeps_the_new_build() {
        let dir = tempfile::tempdir().unwrap();
        let n = Notifier::new(Paths::new(dir.path()));
        n.app_seen(Some("29; 0.29 (ad7cdb3); Pixel 9 Pro, Android 17"), 1);
        n.app_seen(Some("108; 0.108 (a7138de); Pixel 9 Pro, Android 17"), 1);
        n.app_seen(Some("29; 0.29 (ad7cdb3); Pixel 9 Pro, Android 17"), -1);
        let apps: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("apps.json")).unwrap()).unwrap();
        let e = &apps["Pixel 9 Pro, Android 17"];
        assert_eq!((e["code"].as_u64(), e["version"].as_str(), e["connected"].as_i64()), (Some(108), Some("0.108 (a7138de)"), Some(1)), "{apps}");
    }

    #[test]
    fn clip_adds_ellipsis() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 4), "abc");
    }

    // ---- Port of TS `test/push.ts` (events from questions, boss chat and worker states; the
    // /api/push stream with replay and heartbeats; 24 h retention; the app build endpoints).

    fn put(p: &std::path::Path, v: &serde_json::Value) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, v.to_string()).unwrap();
    }

    fn status(home: &std::path::Path, name: &str, state: &str, headline: &str) {
        let now = now_ms();
        put(
            &home.join(format!("agents/{name}/status.json")),
            &serde_json::json!({ "name": name, "role": "worker", "state": state, "headline": headline, "milestones": [], "completed": 0,
                "started": now, "updated": now, "heartbeat": now, "pid": std::process::id(), "cost": 0, "tokens": 0, "activity": [], "activityAt": 0, "pending": [] }),
        );
    }

    fn lines(home: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(home.join("notify.jsonl")).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// What a client reads from `/api/push` within `ms`.
    async fn read(n: &Arc<Notifier>, last_event_id: Option<&str>, since: Option<&str>, ms: u64) -> String {
        use futures_util::StreamExt;
        let mut h = HeaderMap::new();
        if let Some(l) = last_event_id {
            h.insert("last-event-id", l.parse().unwrap());
        }
        let (_stop_tx, stop) = tokio::sync::watch::channel(false);
        let resp = push_stream(n.clone(), &h, since, Duration::from_millis(300), stop);
        let mut body = resp.into_body().into_data_stream();
        let mut text = String::new();
        let end = tokio::time::Instant::now() + Duration::from_millis(ms);
        while let Ok(Some(Ok(c))) = tokio::time::timeout_at(end, body.next()).await {
            text.push_str(&String::from_utf8_lossy(&c));
        }
        text
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_events_stream_replay_and_app_build() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let now = now_ms();
        // An old event (> 24 h) and one recent one, written by an earlier run.
        let old = serde_json::json!({ "id": 7, "at": now - 25 * 3_600_000, "kind": "boss", "tag": "chat:1", "title": "t", "body": "old" });
        let recent = serde_json::json!({ "id": 8, "at": now - 3_600_000, "kind": "boss", "tag": "chat:2", "title": "t", "body": "recent" });
        std::fs::write(home.join("notify.jsonl"), format!("{old}\n{recent}\n")).unwrap();
        // A question asked while perch was down.
        let q1 = serde_json::json!({ "id": "q1", "ts": now, "worker": "w1", "question": "Deploy now?" });
        put(&home.join("questions/q1.json"), &q1);
        for w in ["w1", "w2", "w3"] {
            status(&home, w, "working", "");
        }
        let n = Arc::new(Notifier::new(Paths::new(&home)));
        let l = lines(&home);
        assert!(!l.iter().any(|e| e["id"] == 7) && l.iter().any(|e| e["id"] == 8), "load: events older than 24 h dropped, recent kept");

        n.check();
        let ev = lines(&home);
        assert!(ev.len() == 2 && ev[1]["kind"] == "question" && ev[1]["tag"] == "q:q1" && ev[1]["id"] == 9, "first look: an open question without an event gets one (id continues at 9): {ev:?}");
        n.check();
        assert_eq!(lines(&home).len(), 2, "no change, no event");

        let live = {
            let n = n.clone();
            tokio::spawn(async move { read(&n, None, None, 600).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Changes while a client listens.
        put(&home.join("questions/q2.json"), &serde_json::json!({ "id": "q2", "ts": now, "question": "Which model?" }));
        let mut a = q1.clone();
        a["answered"] = serde_json::json!({ "ts": now, "text": "yes" });
        put(&home.join("questions/q1.json"), &a);
        std::fs::write(
            home.join("chat.jsonl"),
            format!("{}\n{}\n", serde_json::json!({ "ts": now_ms(), "from": "user", "text": "hi" }), serde_json::json!({ "ts": now_ms() + 1, "from": "boss", "text": "Done: x" })),
        )
        .unwrap();
        status(&home, "w1", "done", "shipped it");
        status(&home, "w2", "stopped", "");
        status(&home, "w3", "dead", "was building");
        n.check();
        let live = live.await.unwrap();
        let ev: Vec<serde_json::Value> = lines(&home).into_iter().skip(2).collect();
        let kinds: Vec<String> = ev.iter().map(|e| format!("{}:{}", e["kind"].as_str().unwrap(), e["tag"].as_str().unwrap())).collect();
        assert!(kinds.contains(&"question:q:q2".into()), "new question -> question event: {kinds:?}");
        assert!(kinds.contains(&"closed:q:q1".into()), "answered question -> closed event with its tag");
        assert!(ev.iter().any(|e| e["kind"] == "boss" && e["body"] == "Done: x") && !ev.iter().any(|e| e["body"] == "hi"), "boss chat line -> event; the user's own line -> none");
        assert!(ev.iter().any(|e| e["kind"] == "finished" && e["worker"] == "w1" && e["body"] == "shipped it"), "worker done -> finished with its headline");
        assert!(!ev.iter().any(|e| e["worker"] == "w2"), "worker stopped -> no event");
        assert!(ev.iter().any(|e| e["kind"] == "dead" && e["worker"] == "w3"), "worker dead -> dead event");
        assert!(live.contains("event: hello\ndata: {\"last\":9}"), "new client: hello with the current id, no backlog: {live}");
        assert!(!live.contains("id: 9\n"), "no backlog for a new client");
        assert!(ev.iter().all(|e| live.contains(&format!("id: {}\n", e["id"]))), "live client got every new event");
        assert!(live.contains(": hb"), "heartbeat comment");

        let replay = read(&n, Some("9"), None, 200).await;
        assert!(
            ev.iter().all(|e| replay.contains(&format!("id: {}\n", e["id"]))) && !replay.contains("id: 9\n") && !replay.contains("id: 8\n"),
            "Last-Event-ID 9: exactly the events after 9"
        );
        let q = read(&n, None, Some("8"), 200).await;
        assert!(q.contains("id: 9\n") && !q.contains("id: 8\n"), "?since= works like Last-Event-ID");
        let e2 = n.emit(NotifyKind::Boss, "x".into(), "t".into(), "b".into(), None, None);
        assert_eq!(e2.id, ev.last().unwrap()["id"].as_u64().unwrap() + 1, "ids keep rising");

        let p = Paths::new(&home);
        assert!(app_version(&p).status() == 404 && app_apk(&p).status() == 404, "no build published: 404");
        put(&home.join("app-dist/version.json"), &serde_json::json!({ "versionCode": 3, "sha256": "ab" }));
        std::fs::write(home.join("app-dist/perch.apk"), "PK fake").unwrap();
        let v = axum::body::to_bytes(app_version(&p).into_body(), 1 << 20).await.unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&v).unwrap()["versionCode"], 3, "version.json served");
        let apk = app_apk(&p);
        assert_eq!(apk.headers()[header::CONTENT_TYPE], "application/vnd.android.package-archive");
        assert_eq!(&axum::body::to_bytes(apk.into_body(), 1 << 20).await.unwrap()[..], b"PK fake", "apk served with the Android type");
    }

    #[test]
    fn ask_user_chat_line_does_not_emit_duplicate_boss_notification() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let n = Notifier::new(Paths::new(&home));
        n.check();

        let now = now_ms();
        // ask_user writes both questions/<id>.json and a boss chat line with ref: <id>.
        put(&home.join("questions/pmx123.json"), &serde_json::json!({ "id": "pmx123", "ts": now, "worker": "w1", "question": "Ship it?" }));
        std::fs::write(
            home.join("chat.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({ "ts": now + 1, "from": "boss", "text": "w1: Ship it?", "worker": "w1", "ref": "pmx123" }),
                serde_json::json!({ "ts": now + 2, "from": "boss", "text": "Normal update" }),
            ),
        )
        .unwrap();
        n.check();

        let ev = lines(&home);
        assert_eq!(ev.len(), 2, "expected question + normal boss only, got: {ev:?}");
        assert!(ev.iter().any(|e| e["kind"] == "question" && e["tag"] == "q:pmx123"));
        assert!(ev.iter().any(|e| e["kind"] == "boss" && e["body"] == "Normal update"));
        assert!(!ev.iter().any(|e| e["kind"] == "boss" && e["body"] == "w1: Ship it?"));

        // Even if a question was already answered before check() saw its chat line, ref still suppresses boss dup.
        put(
            &home.join("questions/pmx999.json"),
            &serde_json::json!({ "id": "pmx999", "ts": now + 10, "question": "Quick?", "answered": { "ts": now + 11, "text": "yes" } }),
        );
        let existing = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
        std::fs::write(
            home.join("chat.jsonl"),
            format!("{existing}{}\n", serde_json::json!({ "ts": now + 12, "from": "boss", "text": "Quick?", "ref": "pmx999" })),
        )
        .unwrap();
        n.check();
        assert_eq!(lines(&home).len(), 2, "answered question chat line must not emit boss notification");
    }

    #[test]
    fn worker_state_flaps_do_not_spam_dead_or_finished() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let started = now_ms();
        let put_st = |name: &str, state: &str, headline: &str, updated: u64| {
            put(
                &home.join(format!("agents/{name}/status.json")),
                &serde_json::json!({
                    "name": name, "role": "worker", "state": state, "headline": headline,
                    "milestones": [], "completed": 0, "started": started, "updated": updated, "heartbeat": updated,
                    "pid": std::process::id(), "cost": 0, "tokens": 0, "activity": [], "activityAt": 0, "pending": []
                }),
            );
        };
        put_st("w-stop", "stopped", "ended", started);
        put_st("w-done", "working", "working", started);
        let n = Notifier::new(Paths::new(&home));
        n.check();

        // 1. Stopped -> Dead -> Stopped -> Dead flap must emit ZERO dead notifications.
        put_st("w-stop", "dead", "ended", started);
        n.check();
        put_st("w-stop", "stopped", "ended", started);
        n.check();
        put_st("w-stop", "dead", "ended", started);
        n.check();
        assert!(lines(&home).is_empty(), "stopped->dead flap must not notify: {:?}", lines(&home));

        // 2. Working -> Done emits once; Done -> Offline -> Done with same updated must NOT re-emit;
        //    Done -> Working -> Done with a new updated DOES emit again.
        put_st("w-done", "done", "first pass", started + 1000);
        n.check();
        assert_eq!(lines(&home).len(), 1);
        put_st("w-done", "offline", "first pass", started + 1000);
        n.check();
        put_st("w-done", "done", "first pass", started + 1000);
        n.check();
        assert_eq!(lines(&home).len(), 1, "done->offline->done flap must not re-notify");
        put_st("w-done", "working", "follow-up", started + 2000);
        n.check();
        put_st("w-done", "done", "second pass", started + 3000);
        n.check();
        assert_eq!(lines(&home).len(), 2, "distinct second finish must still notify");
        assert_eq!(lines(&home)[1]["body"], "second pass");
    }
}

//! The `/api/push` link (`PushService.loop/listen/dispatch`): one Server-Sent Events connection to
//! perch, reconnect with backoff 2..60 s (reset after a minute up, or at once when the shim kicks
//! on a network change), `Last-Event-ID` so nothing is missed, `X-Perch-App` naming the build.

use crate::engine::{Engine, lock, reason};
use crate::http::{HttpError, Request};
use crate::notify;
use crate::sse::{Item, Lines, Parser};
use crate::util::opt_long;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The server sends a heartbeat every 120 s.
pub const READ_TIMEOUT_MS: u64 = 300_000;

/// The next backoff after a wait (`kicked` = the wait was cut short: try again at once).
pub fn next_backoff(backoff: u64, kicked: bool) -> u64 {
    if kicked { 2 } else { (backoff * 2).min(60) }
}

impl Engine {
    pub fn push_start(self: &Arc<Self>) {
        self.push.running.store(true, Ordering::SeqCst);
        let mut alive = lock(&self.push.alive);
        if *alive {
            return;
        }
        *alive = true;
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("perch-push".into())
            .spawn(move || {
                me.push_loop();
                *lock(&me.push.alive) = false;
            });
        if spawned.is_err() {
            *alive = false;
        }
    }

    pub fn push_stop(&self) {
        self.push.running.store(false, Ordering::SeqCst);
        self.push_kick();
    }

    /// Drop the current connection (if any) and end the backoff wait.
    pub fn push_kick(&self) {
        *lock(&self.push.kicked) = true;
        self.push.wake.notify_all();
        self.push.kick.kick();
    }

    pub fn push_running(&self) -> bool {
        *lock(&self.push.alive)
    }

    /// Waits `secs` unless kicked; true if kicked.
    fn backoff_wait(&self, secs: u64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        let mut k = lock(&self.push.kicked);
        loop {
            if *k {
                *k = false;
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            k = self
                .push
                .wake
                .wait_timeout(k, deadline - now)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    fn running(&self) -> bool {
        self.push.running.load(Ordering::SeqCst)
    }

    pub(crate) fn push_loop(self: &Arc<Self>) {
        let mut backoff = 2;
        while self.running() {
            let server = self.server();
            let t0 = self.now();
            if let Err(e) = self.listen(&server) {
                if !self.running() {
                    break;
                }
                self.log(&format!("push link: {} {}", e.kind, e.msg));
                if self.now() - t0 > 60_000 {
                    backoff = 2; // it was up for a while
                }
                self.set_link(&format!("offline: {} (retry in {backoff} s)", reason(&e)));
            }
            let kicked = self.backoff_wait(backoff);
            backoff = next_backoff(backoff, kicked);
        }
    }

    pub(crate) fn set_link(&self, text: &str) {
        *lock(&self.link) = text.to_string();
        self.host.call("status", &notify::status_spec(text));
    }

    /// The locale's short time ("10:42"), from the shim; UTC HH:MM without one.
    fn time_short(&self, ms: i64) -> String {
        match self
            .host
            .call("timeShort", &json!({"ms": ms}))
            .get("text")
            .and_then(Value::as_str)
        {
            Some(t) => t.to_string(),
            None => {
                let m = ms.div_euclid(60_000).rem_euclid(24 * 60);
                format!("{:02}:{:02}", m / 60, m % 60)
            }
        }
    }

    /// `X-Perch-App`: which build runs where (perch shows it under Devices).
    pub fn app_header(&self) -> String {
        format!(
            "{}; {}; {}",
            self.cfg.version_code, self.cfg.version_name, self.cfg.device
        )
    }

    fn listen(self: &Arc<Self>, server: &str) -> Result<(), HttpError> {
        let url = format!("{server}api/push");
        let mut req = Request::new("GET", &url, READ_TIMEOUT_MS);
        req.headers.push(("Accept", "text/event-stream".into()));
        req.headers.push(("X-Perch-App", self.app_header()));
        let last = lock(&self.prefs).d.last_event_id;
        if last >= 0 {
            req.headers.push(("Last-Event-ID", last.to_string()));
        }
        let r = (|| {
            let mut resp = self.http.send(&req, Some(&self.push.kick))?;
            if resp.status != 200 {
                return Err(HttpError::new(
                    "IOException",
                    format!("HTTP {}", resp.status),
                ));
            }
            self.report_running();
            self.set_link(&format!("connected since {}", self.time_short(self.now())));
            self.update_check(false, false);
            let mut lines = Lines::new(resp.reader());
            let mut p = Parser::default();
            while let Some(line) = lines
                .next_line()
                .map_err(|e| HttpError::new(io_kind(&e), e.to_string()))?
            {
                match p.line(&line) {
                    Some(Item::Event { event, id, data }) => {
                        self.dispatch(&event, id.as_deref(), &data)
                    }
                    Some(Item::Heartbeat) => self.update_check(false, false), // at most hourly
                    None => {}
                }
            }
            Err(HttpError::new("EOFException", "server closed the stream"))
        })();
        self.push.kick.clear();
        r
    }

    /// One event: `hello` starts a new install from now (no backlog), `notify` becomes a
    /// notification and moves Last-Event-ID. Holds the wake lock while it works.
    pub fn dispatch(self: &Arc<Self>, event: &str, id: Option<&str>, data: &str) {
        self.host.call("wake", &json!({"on": true}));
        let r = (|| -> Result<(), String> {
            let o: Value = serde_json::from_str(data).map_err(|e| e.to_string())?;
            if !o.is_object() {
                return Err("not a JSON object".into());
            }
            if event == "hello" {
                let server_last = opt_long(&o, "last", 0);
                let mut p = lock(&self.prefs);
                if p.d.last_event_id < 0 || p.d.last_event_id > server_last {
                    p.d.last_event_id = server_last;
                    let _ = p.save();
                }
            } else if event == "notify" {
                let parsed_id = match id {
                    Some(id) => Some(id.parse::<i64>().map_err(|_| format!("bad id {id}"))?),
                    None => None,
                };
                if let Some(id) = parsed_id {
                    let mut p = lock(&self.prefs);
                    if id <= p.d.last_event_id {
                        return Ok(());
                    }
                    p.d.last_event_id = id;
                    let _ = p.save();
                }
                self.show(&o);
            }
            Ok(())
        })();
        if let Err(e) = r {
            self.log(&format!("bad event: {e}"));
        }
        self.host.call("wake", &json!({"on": false}));
    }

    /// `Notifier.show`: the notification, and for an approval a receipt to perch (best effort).
    pub fn show(self: &Arc<Self>, e: &Value) {
        let spec = notify::spec(e, self.now());
        if let Some(tag) = spec.get("cancel") {
            self.host.call("cancel", &json!({"tag": tag}));
            return;
        }
        // While the dashboard is visible, the user is already reading boss chat replies;
        // suppress boss notifications (never suppress approvals, questions, or workers).
        if spec.get("channel").and_then(Value::as_str) == Some(notify::CH_BOSS)
            && self.visible.load(Ordering::SeqCst)
        {
            return;
        }
        let shown = self
            .host
            .call("notify", &spec)
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(id) = spec["approve"].get("id").and_then(Value::as_str) {
            self.post_later(
                format!("api/approvals/{id}/notified"),
                json!({"by": "phone", "shown": shown}),
                "receipt",
            );
        }
    }
}

fn io_kind(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "SocketTimeoutException",
        std::io::ErrorKind::UnexpectedEof => "EOFException",
        _ => "IOException",
    }
}

#[cfg(test)]
mod tests {
    use super::next_backoff;

    #[test]
    fn backoff_doubles_to_a_minute_and_resets_on_kick() {
        let mut b = 2;
        let mut seen = vec![b];
        for _ in 0..7 {
            b = next_backoff(b, false);
            seen.push(b);
        }
        assert_eq!(seen, vec![2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(next_backoff(60, true), 2);
    }
}

//! Bounded background spend service with progress heartbeats, watchdog, deadline,
//! exponential backoff, and generation-compatible snapshots.
//! Parity port of `web/spend.ts` (`96f524f`).

use crate::index::{spend_roster_key, IndexedSpend, SpendIndex};
use perch_core::fs_util::now_ms;
use perch_core::paths::Paths;
use perch_types::{SpendIndexStatus, SpendOwner, SpendSnapshot};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

pub const DEFAULT_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(90);
pub const STALE_AFTER_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq)]
pub enum SpendReply {
    Progress,
    Result(Option<IndexedSpend>),
}

pub type Disposer = Box<dyn FnOnce() + Send>;
pub type UpdateFn = Arc<dyn Fn(SpendReply) + Send + Sync>;
pub type StartFn = Arc<dyn Fn(Vec<SpendOwner>, UpdateFn) -> Disposer + Send + Sync>;
pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

struct ActiveAttempt {
    id: u64,
    key: String,
    cancel: Option<Disposer>,
    watchdog: Option<JoinHandle<()>>,
    deadline: Option<JoinHandle<()>>,
}

struct State {
    last: Option<(String, IndexedSpend)>,
    failed: bool,
    attempt: Option<ActiveAttempt>,
    next_id: u64,
    backoff_until: u64,
    failures: u32,
}

/// One complete roster generation per amount. Keep a matching last result if a scan stalls.
#[derive(Clone)]
pub struct SpendService {
    inner: Arc<Mutex<State>>,
    start: StartFn,
    changed: Arc<dyn Fn() + Send + Sync>,
    timeout: Duration,
    deadline: Duration,
    clock: ClockFn,
}

impl SpendService {
    pub fn new(
        start: impl Fn(Vec<SpendOwner>, UpdateFn) -> Disposer + Send + Sync + 'static,
        changed: impl Fn() + Send + Sync + 'static,
        timeout: Duration,
    ) -> Self {
        Self::with_options(
            Arc::new(start),
            Arc::new(changed),
            timeout,
            DEFAULT_DEADLINE,
            Arc::new(now_ms),
        )
    }

    pub fn with_default_timeout(
        start: impl Fn(Vec<SpendOwner>, UpdateFn) -> Disposer + Send + Sync + 'static,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::new(start, changed, DEFAULT_WATCHDOG_TIMEOUT)
    }

    pub fn with_options(
        start: StartFn,
        changed: Arc<dyn Fn() + Send + Sync>,
        timeout: Duration,
        deadline: Duration,
        clock: ClockFn,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(State {
                last: None,
                failed: false,
                attempt: None,
                next_id: 0,
                backoff_until: 0,
                failures: 0,
            })),
            start,
            changed,
            timeout,
            deadline,
            clock,
        }
    }

    /// Create a production `SpendService` backed by a bounded Tokio `SpendIndex` task.
    pub fn with_tokio_index(
        paths: Paths,
        cache: PathBuf,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let index = Arc::new(tokio::sync::Mutex::new(SpendIndex::with_options(
            paths,
            cache,
            4,
            Box::new(|| {}),
        )));
        let start = move |agents: Vec<SpendOwner>, update: UpdateFn| -> Disposer {
            let index = Arc::clone(&index);
            let update_done = Arc::clone(&update);
            let handle = tokio::spawn(async move {
                let mut guard = index.lock().await;
                let update_pulse = Arc::clone(&update);
                // Rebind pulse to forward heartbeats while keeping `previous` cache intact.
                guard.set_pulse(Box::new(move || {
                    update_pulse(SpendReply::Progress);
                }));
                let res = guard.scan(&agents).await;
                guard.set_pulse(Box::new(|| {}));
                drop(guard);
                update_done(SpendReply::Result(Some(res)));
            });
            let abort = handle.abort_handle();
            Box::new(move || {
                abort.abort();
            })
        };
        Self::with_default_timeout(start, changed)
    }

    pub fn refresh(&self, agents: Vec<SpendOwner>) {
        let now = (self.clock)();
        let key = spend_roster_key(&agents);
        let attempt_id = {
            let mut st = self.inner.lock().unwrap();
            if st.attempt.is_some() || now < st.backoff_until {
                return;
            }
            st.next_id += 1;
            let id = st.next_id;
            st.attempt = Some(ActiveAttempt {
                id,
                key,
                cancel: None,
                watchdog: None,
                deadline: None,
            });
            id
        };

        self.arm_watchdog(attempt_id);
        self.arm_deadline(attempt_id);

        let svc = self.clone();
        let update: UpdateFn = Arc::new(move |reply: SpendReply| {
            let is_active = {
                let st = svc.inner.lock().unwrap();
                st.attempt.as_ref().is_some_and(|a| a.id == attempt_id)
            };
            if !is_active {
                return;
            }
            match reply {
                SpendReply::Progress => svc.arm_watchdog(attempt_id),
                SpendReply::Result(result) => svc.finish(attempt_id, result),
            }
        });

        let disposer = (self.start)(agents, update);

        let stale_disposer = {
            let mut st = self.inner.lock().unwrap();
            if let Some(active) = st.attempt.as_mut().filter(|a| a.id == attempt_id) {
                active.cancel = Some(disposer);
                None
            } else {
                Some(disposer)
            }
        };
        if let Some(cancel) = stale_disposer {
            cancel();
        }
    }

    fn arm_watchdog(&self, attempt_id: u64) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let svc = self.clone();
        let timeout = self.timeout;
        let handle = rt.spawn(async move {
            tokio::time::sleep(timeout).await;
            svc.finish(attempt_id, None);
        });

        let mut st = self.inner.lock().unwrap();
        if let Some(active) = st.attempt.as_mut().filter(|a| a.id == attempt_id) {
            if let Some(old) = active.watchdog.replace(handle) {
                old.abort();
            }
        } else {
            handle.abort();
        }
    }

    fn arm_deadline(&self, attempt_id: u64) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let svc = self.clone();
        let deadline = self.deadline;
        let handle = rt.spawn(async move {
            tokio::time::sleep(deadline).await;
            svc.finish(attempt_id, None);
        });

        let mut st = self.inner.lock().unwrap();
        if let Some(active) = st.attempt.as_mut().filter(|a| a.id == attempt_id) {
            if let Some(old) = active.deadline.replace(handle) {
                old.abort();
            }
        } else {
            handle.abort();
        }
    }

    fn finish(&self, attempt_id: u64, result: Option<IndexedSpend>) {
        let cancel = {
            let mut st = self.inner.lock().unwrap();
            if !st.attempt.as_ref().is_some_and(|a| a.id == attempt_id) {
                return;
            }
            let active = st.attempt.take().unwrap();
            if let Some(w) = active.watchdog {
                w.abort();
            }
            if let Some(d) = active.deadline {
                d.abort();
            }
            st.failed = result.is_none();
            if let Some(res) = result {
                st.last = Some((active.key, res));
                st.failures = 0;
            } else {
                st.failures = st.failures.saturating_add(1);
                let shift = st.failures.min(8);
                let delay = (500u64.saturating_mul(1u64 << shift)).min(120_000);
                st.backoff_until = (self.clock)().saturating_add(delay);
            }
            active.cancel
        };

        if let Some(cancel_fn) = cancel {
            cancel_fn();
        }
        (self.changed)();
    }

    /// Per-owner split (own / subagents) of the last scan of exactly this roster.
    pub fn owners(&self, agents: &[SpendOwner]) -> std::collections::BTreeMap<String, crate::OwnerSpend> {
        let key = spend_roster_key(agents);
        let st = self.inner.lock().unwrap();
        st.last.as_ref().filter(|(k, _)| *k == key).map(|(_, v)| v.owners.clone()).unwrap_or_default()
    }

    pub fn snapshot(&self, agents: &[SpendOwner]) -> SpendSnapshot {
        let key = spend_roster_key(agents);
        let (value, failed) = {
            let st = self.inner.lock().unwrap();
            let v = st
                .last
                .as_ref()
                .filter(|(k, _)| *k == key)
                .map(|(_, v)| v.clone());
            (v, st.failed)
        };
        let now = (self.clock)();
        let stale = value
            .as_ref()
            .is_some_and(|v| now.saturating_sub(v.at) > STALE_AFTER_MS);
        let partial = value.as_ref().is_some_and(|v| {
            v.missing > 0 || v.pending > 0 || v.stale_inputs > 0 || v.mirrors > 0
        });
        let index = if failed {
            SpendIndexStatus::Unavailable
        } else if value.is_none() {
            SpendIndexStatus::Scanning
        } else if stale {
            SpendIndexStatus::Stale
        } else if partial {
            SpendIndexStatus::Partial
        } else {
            SpendIndexStatus::Ready
        };
        SpendSnapshot {
            usd: value.as_ref().map(|v| v.usd),
            missing: value.as_ref().map_or(0, |v| v.missing),
            pending: value.as_ref().map_or(0, |v| v.pending),
            stale_inputs: value.as_ref().map_or(0, |v| v.stale_inputs),
            mirrors: value
                .as_ref()
                .map_or_else(|| agents.iter().filter(|a| a.node.is_some()).count(), |v| v.mirrors),
            offline: agents
                .iter()
                .filter(|a| a.node.is_some() && a.offline == Some(true))
                .count(),
            at: value.as_ref().map(|v| v.at),
            index,
        }
    }
}

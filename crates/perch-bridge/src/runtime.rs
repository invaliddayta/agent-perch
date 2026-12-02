//! Shared runtime state machine for both boss and worker roles:
//! status persistence, 12x5m activity buckets, context% calculation, inbox drain/recheck/receipts,
//! 3-try drop, Escape hold + unrestoreEditor, stop-race guard (`perch_abort`/`starting_until`).

use crate::protocol::*;
use perch_core::fs_util::{append_jsonl, read_json, write_json};
use perch_core::paths::{pi_dir, Paths};
use perch_core::store::{
    clear_picked, drain_inbox, hold_picked, image_content_b64, read_picked, read_status, send_msg,
    write_receipt,
};
use perch_types::*;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

pub const BUCKET_MS: u64 = 5 * 60_000;
pub const BUCKETS: usize = 12;

pub fn lands(text: &str, expect: &str) -> bool {
    text == expect || text.contains(expect)
}

#[derive(Debug)]
pub struct RuntimeState {
    pub paths: Paths,
    pub name: String,
    pub role: Role,
    pub host_pid: u32,
    pub tmux_session: Option<String>,
    pub has_ui: bool,
    pub mode: Option<String>,
    pub cwd: String,
    pub is_idle: bool,
    pub has_pending: bool,
    pub current_model: Option<String>,
    pub current_thinking: Option<String>,
    pub status: Option<Status>,
    pub last_save: u64,
    pub dirty_save_at: Option<u64>,
    pub last_heartbeat_tick: u64,
    pub last_pump_tick: u64,
    pub next_pump_at: Option<u64>,
    pub starting_until: u64,
    pub last_applied_model_key: String,
    pub last_assistant_text: String,
    pub last_assistant_error: Option<String>,
    pub handing: Option<Picked>,
    pub perch_abort: bool,
    pub interrupted: HashSet<String>,
    pub aborted_at: u64,
    pub signalled: Option<String>,
    /// Perch ended this pi on purpose (an `end` message): it stays `stopped` whatever follows
    /// (the abort, settle and SIGHUP of a closing tmux), so it never reads as dead.
    pub ending: bool,
    /// Scheduled routine worker (`PERCH_ROUTINE=1`): self-ends on `report(finished: true)`.
    pub routine: bool,
    pub tools: BTreeMap<String, ActiveTool>,
    /// User messages of the session (ts, text): seeded from the entries at session start (so a
    /// restarted pi still finds messages that landed before the crash), refreshed on settle.
    pub session_texts_cache: Vec<crate::protocol::SessionText>,
    pub last_done_flag: bool,
}

impl RuntimeState {
    pub fn new(
        paths: Paths,
        name: String,
        role: Role,
        host_pid: u32,
        tmux_session: Option<String>,
    ) -> Self {
        let initial_done = read_status(&paths, &name).is_some_and(|s| s.state == State::Done);
        let routine = role == Role::Worker
            && std::env::var("PERCH_ROUTINE").ok().as_deref() == Some("1");
        Self {
            paths,
            name,
            role,
            host_pid,
            tmux_session,
            has_ui: false,
            mode: None,
            cwd: String::new(),
            is_idle: true,
            has_pending: false,
            current_model: None,
            current_thinking: None,
            status: None,
            last_save: 0,
            dirty_save_at: None,
            last_heartbeat_tick: 0,
            last_pump_tick: 0,
            next_pump_at: None,
            starting_until: 0,
            last_applied_model_key: String::new(),
            last_assistant_text: String::new(),
            last_assistant_error: None,
            handing: None,
            perch_abort: false,
            interrupted: HashSet::new(),
            aborted_at: 0,
            signalled: None,
            ending: false,
            routine,
            tools: BTreeMap::new(),
            session_texts_cache: Vec::new(),
            last_done_flag: initial_done,
        }
    }

    pub fn is_started(&self) -> bool {
        self.status.is_some()
    }

    pub fn blocked(&self, now: u64) -> bool {
        (self.perch_abort && !self.is_idle) || now < self.starting_until
    }

    pub fn save(&mut self, force: bool, now: u64) {
        let Some(ref mut st) = self.status else {
            return;
        };
        if !force && now.saturating_sub(self.last_save) < 2000 {
            self.dirty_save_at.get_or_insert(now + 2000);
            return;
        }
        self.dirty_save_at = None;
        self.last_save = now;
        st.heartbeat = now;
        let _ = write_json(&self.paths.status(&self.name), st);
    }

    pub fn set_state(
        &mut self,
        state: State,
        error: Option<Option<String>>,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        if self.status.is_none() {
            return;
        }
        self.update(now, |st| {
            st.state = state;
            if let Some(err_val) = error {
                st.error = err_val;
            }
        });
        self.sync_done_flag(cmds);
    }

    /// Change the status, log a new state or headline to `events.jsonl`, and save it.
    pub fn update(&mut self, now: u64, change: impl FnOnce(&mut Status)) {
        let Some(ref mut st) = self.status else {
            return;
        };
        let before = (st.state, st.headline.clone());
        change(st);
        if self.ending {
            st.state = State::Stopped;
        }
        st.updated = now;
        if before != (st.state, st.headline.clone()) {
            let _ = append_jsonl(
                &self.paths.events(&self.name),
                &AgentEvent {
                    ts: now,
                    state: st.state,
                    headline: st.headline.clone(),
                },
            );
        }
        self.save(true, now);
    }

    pub fn sync_done_flag(&mut self, cmds: &mut Vec<BridgeCommand>) {
        if self.role != Role::Worker {
            return;
        }
        let is_done = self
            .status
            .as_ref()
            .map(|s| s.state == State::Done)
            .unwrap_or(false);
        if is_done != self.last_done_flag {
            self.last_done_flag = is_done;
            cmds.push(BridgeCommand::DoneFlag { done: is_done });
        }
    }

    pub fn roll(&mut self, n: u32, now: u64) {
        let Some(ref mut st) = self.status else {
            return;
        };
        if st.activity.len() != BUCKETS {
            st.activity = vec![0; BUCKETS];
        }
        let cur_bucket = now / BUCKET_MS;
        let prev_bucket = st.activity_at / BUCKET_MS;
        let shift = cur_bucket.saturating_sub(prev_bucket).min(BUCKETS as u64) as usize;
        if shift > 0 {
            st.activity.drain(0..shift);
            st.activity.extend(std::iter::repeat_n(0, shift));
        }
        st.activity_at = now;
        st.activity[BUCKETS - 1] = st.activity[BUCKETS - 1].saturating_add(n);
    }

    pub fn update_busy_tool(&mut self) {
        let Some(ref mut st) = self.status else {
            return;
        };
        st.tool = self.tools.values().min_by_key(|t| t.since).cloned();
    }

    /// Set context% and token counts, only when the current branch has a measured assistant
    /// reply after the latest compaction. pi compacts at `window - reserveTokens`, read from
    /// `<pi_dir>/settings.json` overridden by `<cwd>/.pi/settings.json`.
    pub fn set_context(
        &mut self,
        usage: Option<&ContextUsageSnapshot>,
        branch: &[SessionEntrySummary],
    ) {
        let Some(ref mut st) = self.status else {
            return;
        };
        let (context, ctx_tokens, ctx_window, ctx_limit) = match usage {
            None => (None, None, None, None),
            Some(u) => {
                let compaction = |path: &Path| {
                    read_json::<serde_json::Value>(path).and_then(|v| v.get("compaction").cloned())
                };
                let layers = [
                    compaction(&Path::new(&self.cwd).join(".pi").join("settings.json")),
                    compaction(&pi_dir().join("settings.json")),
                ];
                let layers = layers.iter().flatten();
                let window = u.context_window;
                let enabled = layers.clone().find_map(|c| c.get("enabled")?.as_bool());
                let limit = if enabled == Some(false) {
                    window
                } else {
                    let reserve = self
                        .current_model
                        .as_deref()
                        .filter(|m| !m.is_empty())
                        .and_then(|m| {
                            layers.clone().find_map(|c| {
                                c.get("modelOverrides")?.get(m)?.get("reserveTokens")?.as_u64()
                            })
                        })
                        .or_else(|| {
                            layers.clone().find_map(|c| c.get("reserveTokens")?.as_u64())
                        })
                        .unwrap_or(16_384);
                    if reserve > 0 && reserve < window {
                        window - reserve
                    } else {
                        window
                    }
                };
                let measured = branch
                    .iter()
                    .rev()
                    .take_while(|e| e.entry_type != "compaction")
                    .any(|e| {
                        e.entry_type == "message"
                            && e.role.as_deref() == Some("assistant")
                            && e.has_usage
                            && !matches!(e.stop_reason.as_deref(), Some("aborted" | "error"))
                    });
                match u.tokens {
                    Some(tokens) if measured && limit > 0 => {
                        let pct = ((tokens as f64 / limit as f64) * 100.0).round() as u32;
                        (Some(pct), Some(tokens), Some(window), Some(limit))
                    }
                    _ => (None, None, Some(window), Some(limit)),
                }
            }
        };
        st.context = context;
        st.ctx_tokens = ctx_tokens;
        st.ctx_window = ctx_window;
        st.ctx_limit = ctx_limit;
    }

    /// Initialize status on `session_start` (or in-place adoption).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        cwd: String,
        session_file: Option<String>,
        model: Option<String>,
        thinking: Option<String>,
        has_ui: bool,
        mode: Option<String>,
        context_usage: Option<&ContextUsageSnapshot>,
        entries: &[SessionEntrySummary],
        branch: &[SessionEntrySummary],
        desired_model: Option<&ModelChoice>,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) -> Option<Status> {
        self.cwd = cwd;
        self.has_ui = has_ui;
        self.mode = mode;
        self.current_model = model.clone();
        self.current_thinking = thinking.clone();

        self.session_texts_cache = entries
            .iter()
            .filter(|e| e.entry_type == "message" && e.role.as_deref() == Some("user"))
            .filter_map(|e| e.text.clone().map(|text| crate::protocol::SessionText { ts: e.timestamp.unwrap_or(0), text }))
            .collect();

        let prev = read_status(&self.paths, &self.name);
        let mut cost = 0.0_f64;
        let mut tokens = 0_u64;
        let mut compacted: Option<u64> = None;
        for e in entries {
            if e.entry_type == "compaction" {
                compacted = e.timestamp;
            }
            if e.entry_type == "message" && e.role.as_deref() == Some("assistant") {
                cost += e.cost_total.unwrap_or(0.0);
                tokens = tokens.saturating_add(e.total_tokens.unwrap_or(0));
            }
        }
        let state = match &prev {
            Some(p) if p.pid == self.host_pid && p.state == State::Done => State::Done,
            _ => State::Idle,
        };
        let headline = prev
            .as_ref()
            .map(|p| p.headline.clone())
            .unwrap_or_else(|| {
                if self.role == Role::Boss {
                    "ready".into()
                } else {
                    "starting".into()
                }
            });
        let activity = prev
            .as_ref()
            .filter(|p| p.activity.len() == BUCKETS)
            .map(|p| p.activity.clone())
            .unwrap_or_else(|| vec![0; BUCKETS]);

        if self.role == Role::Worker && prev.as_ref().and_then(|p| p.routine) == Some(true) {
            self.routine = true;
        }
        let st = Status {
            name: self.name.clone(),
            role: self.role,
            state,
            headline: headline.clone(),
            milestones: prev.as_ref().map(|p| p.milestones.clone()).unwrap_or_default(),
            completed: prev.as_ref().map(|p| p.completed).unwrap_or(0),
            started: now,
            updated: now,
            heartbeat: now,
            pid: self.host_pid,
            tmux: self.tmux_session.clone(),
            model,
            thinking,
            cost,
            tokens,
            context: None,
            ctx_tokens: None,
            ctx_window: None,
            ctx_limit: None,
            compacted,
            activity,
            activity_at: prev.as_ref().map(|p| p.activity_at).unwrap_or(now),
            pending: prev.as_ref().map(|p| p.pending.clone()).unwrap_or_default(),
            session_file,
            error: None,
            signal: None,
            tool: None,
            caps: Some(vec!["notify".into()]),
            where_dir: prev.as_ref().and_then(|p| p.where_dir.clone()),
            node: None,
            identity: std::env::var("PERCH_IDENTITY")
                .ok()
                .and_then(|s| Identity::parse(&s))
                .or_else(|| prev.as_ref().and_then(|p| p.identity.clone())),
            offline: None,
            routine: self.routine.then_some(true),
            archived: None,
            mail: None,
            background: None,
            subagent_cost: None,
        };
        self.status = Some(st);
        self.set_context(context_usage, branch);
        self.roll(0, now);
        self.last_applied_model_key = model_key(desired_model);
        let _ = append_jsonl(
            &self.paths.events(&self.name),
            &AgentEvent {
                ts: now,
                state,
                headline,
            },
        );
        self.save(true, now);
        let _ = fs::create_dir_all(self.paths.inbox(&self.name));
        self.last_heartbeat_tick = now;
        self.last_pump_tick = now;
        // Let pi finish starting before injecting anything that waited in the inbox.
        self.next_pump_at = Some(now + 1500);
        self.sync_done_flag(cmds);
        prev
    }

    /// Emit a steering user message to Pi, encoding attached images as base64.
    pub fn deliver(
        &mut self,
        text: &str,
        urgent: bool,
        image_paths: &[String],
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        if !self.is_started() {
            return;
        }
        let mut body = text.to_string();
        let mut images = Vec::new();
        let mut missing = Vec::new();
        for f in image_paths {
            match image_content_b64(Path::new(f)) {
                Some((data, mime)) => images.push(ImageData {
                    data,
                    mime_type: mime.to_string(),
                }),
                None => missing.push(f.as_str()),
            }
        }
        if !missing.is_empty() {
            body.push_str(&format!("\n(could not read: {})", missing.join(", ")));
        }
        if let Some(ref mut h) = self.handing {
            h.expect = Some(body.clone());
        }
        if self.is_idle {
            self.starting_until = now + 5000;
        }
        cmds.push(BridgeCommand::Deliver {
            text: body,
            images,
            urgent,
        });
    }

    pub fn abort(&mut self, cmds: &mut Vec<BridgeCommand>) -> bool {
        if !self.is_started() || self.is_idle {
            return false;
        }
        self.perch_abort = true;
        cmds.push(BridgeCommand::Abort);
        true
    }

    pub fn held_note(&self, cmds: &mut Vec<BridgeCommand>) {
        if !self.has_ui {
            return;
        }
        let n = read_picked(&self.paths, &self.name)
            .into_iter()
            .filter(|m| m.held.is_some())
            .count();
        let text = if n > 0 {
            Some(format!(
                "perch: {n} message{} held for the next run",
                if n > 1 { "s" } else { "" }
            ))
        } else {
            None
        };
        cmds.push(BridgeCommand::SetStatus {
            key: "perch-mail".into(),
            text,
        });
    }

    /// Check `picked/` for messages that landed in session, were interrupted by Escape,
    /// exceeded 3 delivery attempts, or need redelivery.
    pub fn recheck<F>(&mut self, now: u64, cmds: &mut Vec<BridgeCommand>, mut handle_msg: F)
    where
        F: FnMut(&mut Self, &Msg, &mut Vec<BridgeCommand>),
    {
        if !self.is_started() {
            return;
        }
        let mine = read_picked(&self.paths, &self.name);
        if mine.is_empty() {
            return;
        }
        let quiet = self.is_idle && !self.has_pending;
        // As TS `sessionTexts(min(ts) - 1000)`: only user messages since the oldest picked one.
        let since = mine.iter().map(|m| m.msg.ts).min().unwrap_or(0).saturating_sub(1000);
        let mut texts: Vec<String> = self
            .session_texts_cache
            .iter()
            .filter(|t| t.ts == 0 || t.ts >= since)
            .map(|t| t.text.clone())
            .collect();

        for m in mine {
            if self.blocked(now) {
                return;
            }
            if m.held.is_some() {
                continue;
            }
            let ours = m.pid == Some(self.host_pid);
            let picked_at = m.picked_at.unwrap_or(0);
            if ours
                && m.expect.is_some()
                && (!quiet || (now.saturating_sub(picked_at) < 5000 && self.aborted_at < picked_at))
            {
                continue;
            }
            if let Some(ref expect) = m.expect {
                if let Some(pos) = texts.iter().position(|t| lands(t, expect)) {
                    texts.remove(pos);
                    clear_picked(
                        &self.paths,
                        &self.name,
                        &m.msg.id,
                        Some(("landed", Some("found in the session".into()))),
                    );
                    continue;
                }
            } else if matches!(m.msg.kind, MsgKind::Stop | MsgKind::End) {
                clear_picked(
                    &self.paths,
                    &self.name,
                    &m.msg.id,
                    Some(("dropped", Some("its pi was gone before it was handled".into()))),
                );
                continue;
            }

            if let Some(ref expect) = m.expect
                && self.has_ui {
                    cmds.push(BridgeCommand::UnrestoreEditor {
                        text: expect.clone(),
                    });
                    self.held_note(cmds);
                }

            if ours && self.interrupted.contains(&m.msg.id) {
                let mut held_m = m.clone();
                held_m.held = Some(now);
                let _ = hold_picked(&self.paths, &self.name, &held_m);
                write_receipt(
                    &self.paths,
                    &self.name,
                    &m.msg.id,
                    "held",
                    Some("the run was interrupted in the terminal; it lands with the next run".into()),
                );
                self.held_note(cmds);
                continue;
            }

            if m.tries.unwrap_or(0) >= 3 {
                let why = "handed to pi 3 times and it never landed";
                clear_picked(
                    &self.paths,
                    &self.name,
                    &m.msg.id,
                    Some(("dropped", Some(why.into()))),
                );
                if m.msg.from == BOSS && self.name != BOSS {
                    let kind_label = if m.msg.kind == MsgKind::Answer {
                        "answer"
                    } else {
                        "message"
                    };
                    let snippet: String = m.msg.text.chars().take(300).collect();
                    let _ = send_msg(
                        &self.paths,
                        BOSS,
                        Msg::new(&self.name, MsgKind::Notice, format!(
                                "Your {kind_label} to {} ({}) was not delivered: {why}. Send it again if it still matters: {snippet}",
                                self.name, m.msg.id
                            )),
                    );
                }
                continue;
            }

            let why = if ours {
                "pi's queue was cleared".to_string()
            } else {
                format!(
                    "its pi ({}) was gone",
                    m.pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
                )
            };
            write_receipt(&self.paths, &self.name, &m.msg.id, "again", Some(why));
            self.hand(m, now, cmds, &mut handle_msg);
        }
    }

    pub fn hand<F>(&mut self, m: Picked, now: u64, cmds: &mut Vec<BridgeCommand>, handle_msg: &mut F)
    where
        F: FnMut(&mut Self, &Msg, &mut Vec<BridgeCommand>),
    {
        let tries = m.tries.unwrap_or(0) + 1;
        let msg_clone = m.msg.clone();
        self.handing = Some(Picked {
            msg: m.msg,
            picked_at: m.picked_at,
            pid: m.pid,
            expect: None,
            tries: Some(tries),
            held: None,
        });
        handle_msg(self, &msg_clone, cmds);
        let h = self.handing.take().unwrap();
        if h.expect.is_none() {
            clear_picked(&self.paths, &self.name, &h.msg.id, None);
        } else {
            let mut held = h;
            held.picked_at = Some(now);
            held.pid = Some(self.host_pid);
            let _ = hold_picked(&self.paths, &self.name, &held);
        }
    }

    pub fn pump<F>(&mut self, now: u64, cmds: &mut Vec<BridgeCommand>, mut handle_msg: F)
    where
        F: FnMut(&mut Self, &Msg, &mut Vec<BridgeCommand>),
    {
        if !self.is_started() || self.blocked(now) {
            return;
        }
        self.last_pump_tick = now;
        self.recheck(now, cmds, &mut handle_msg);
        if self.blocked(now) {
            return;
        }
        let msgs = drain_inbox(&self.paths, &self.name);
        for msg in msgs {
            let picked = Picked {
                msg,
                picked_at: None,
                pid: None,
                expect: None,
                tries: None,
                held: None,
            };
            self.hand(picked, now, cmds, &mut handle_msg);
            if self.blocked(now) {
                break;
            }
        }
    }

    /// Record a user message landing in the session and clear the oldest matching picked entry.
    pub fn mark_landed(&self, text: &str) {
        for m in read_picked(&self.paths, &self.name) {
            if let Some(ref expect) = m.expect
                && lands(text, expect) {
                    clear_picked(&self.paths, &self.name, &m.msg.id, Some(("landed", None)));
                    return;
                }
        }
    }

    /// Emit `SetModel` / `SetThinking` commands if settings changed.
    pub fn sync_model(&mut self, desired: Option<&ModelChoice>, cmds: &mut Vec<BridgeCommand>) {
        let Some(want) = desired else {
            return;
        };
        let key = model_key(Some(want));
        if key == self.last_applied_model_key {
            return;
        }
        self.last_applied_model_key = key;
        if !want.model.is_empty()
            && let Some((provider, id)) = want.model.split_once('/')
                && self.current_model.as_deref() != Some(want.model.as_str()) {
                    cmds.push(BridgeCommand::SetModel {
                        provider: provider.to_string(),
                        id: id.to_string(),
                    });
                }
        if !want.thinking.is_empty()
            && self.current_thinking.as_deref() != Some(want.thinking.as_str())
        {
            cmds.push(BridgeCommand::SetThinking {
                level: want.thinking.clone(),
            });
        }
    }

    pub fn on_signal(&mut self, sig: &str, now: u64) {
        if self.signalled.is_some() {
            return;
        }
        self.signalled = Some(sig.to_string());
        if let Some(ref mut st) = self.status
            && st.state != State::Stopped {
                st.signal = Some(sig.to_string());
                self.save(true, now);
            }
    }

    pub fn on_shutdown(&mut self, reason: Option<&str>, signal: Option<&str>, now: u64) {
        if let Some(s) = signal
            && self.signalled.is_none() {
                self.signalled = Some(s.to_string());
            }
        if reason == Some("reload") {
            return;
        }
        let Some(ref mut st) = self.status else {
            return;
        };
        if let Some(ref sig) = self.signalled {
            if st.state != State::Stopped {
                st.signal = Some(sig.clone());
                self.save(true, now);
            }
        } else if st.role == Role::Worker
            && !self.ending
            && st.state != State::Done
            && st.headline.trim().is_empty()
            && st.completed == 0
            && now.saturating_sub(st.started) < 15_000
        {
            // Worker exited cleanly within seconds of startup without `end` or any report:
            // keep it non-Stopped so `mark_dead` treats it as a startup failure and alerts boss.
            self.save(true, now);
        } else {
            let mut dummy = Vec::new();
            self.set_state(State::Stopped, None, now, &mut dummy);
        }
    }
}

/// A message for `send_msg`, which fills in its id and ts.
pub fn model_key(c: Option<&ModelChoice>) -> String {
    match c {
        Some(m) => format!("{}\0{}", m.model, m.thinking),
        None => String::new(),
    }
}

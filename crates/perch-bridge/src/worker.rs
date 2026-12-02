//! Worker role engine: 3 tools (`report`, `ask_boss`, `schedule`), system prompt, `settled`/`noProgress`,
//! recovery note after crash, and `done` state notification.

use crate::protocol::*;
use crate::runtime::RuntimeState;
use perch_core::background::{self, Dirs};
use perch_core::fs_util::gen_id;
use perch_core::paths::Paths;
use perch_core::store::{load_settings, send_msg, user_name, write_receipt};
use perch_types::*;
use serde_json::json;
use std::collections::HashSet;

pub fn worker_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "report".into(),
            label: "Report".into(),
            description: "Update your line on the dashboard: a one-line headline, optionally your milestone plan and how many milestones are done, or that the whole task is finished.".into(),
            prompt_snippet: "Update your dashboard headline and milestone progress".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "headline": { "type": "string", "description": "One concrete, current line, numbers where there are any, at most about 100 characters." },
                    "milestones": { "type": "array", "items": { "type": "string" }, "description": "Your plan as 3-8 short milestone names. Replaces the previous plan." },
                    "completed": { "type": "number", "description": "How many milestones, counted from the start of the list, are done." },
                    "finished": { "type": "boolean", "description": "true when the whole task is done." },
                    "quiet": { "type": "boolean", "description": "For scheduled routine workers only: set true with finished: true when nothing needs the boss's attention." },
                    "where": { "type": "string", "description": "Your main working folder (absolute or ~/..., e.g. ~/workflows/x/y), shown on your card. Give it with your first report and when it changes." }
                },
                "required": ["headline"]
            }),
        },
        ToolDef {
            name: "ask_boss".into(),
            label: "Ask boss".into(),
            description: "Ask the boss for a decision or information you cannot get yourself. Returns at once; the answer arrives later as a message starting with [boss answers <id>].".into(),
            prompt_snippet: "Ask the boss for a decision or information".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "The question, answerable without reading your whole session." },
                    "context": { "type": "string", "description": "What you know, what you tried, the options you see and which you would pick." }
                },
                "required": ["question"]
            }),
        },
        ToolDef {
            name: "schedule".into(),
            label: "Schedule".into(),
            description: "Schedule a future reminder/wake-up message for yourself (one-off `at` or recurring `every`), or list/cancel your own scheduled items. Always targets yourself; cannot schedule for other workers or the boss.".into(),
            prompt_snippet: "Schedule a one-off or recurring wake-up message for yourself, or list/cancel your schedules".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["create", "list", "cancel"], "description": "Action to perform (default: create if at/every is set, else list)." },
                    "at": { "type": "string", "description": "One-off fire time: ISO local time, \"08:15\", \"tomorrow 08:15\", or relative like \"+2h\" / \"+30m\"." },
                    "every": { "type": "string", "description": "Recurring systemd OnCalendar spec, e.g. \"*-*-* 08:30:00\" or \"Mon..Fri 09:00\"." },
                    "message": { "type": "string", "description": "Message to deliver to yourself when the schedule fires." },
                    "label": { "type": "string", "description": "Optional short label for this scheduled item." },
                    "id": { "type": "string", "description": "Schedule ID (or label) to cancel when action is \"cancel\"." }
                }
            }),
        },
    ]
}

pub fn worker_prompt(paths: &Paths, name: &str) -> String {
    worker_prompt_for(paths, name, false)
}

pub fn worker_prompt_for(paths: &Paths, name: &str, routine: bool) -> String {
    let u = user_name(&load_settings(paths));
    let routine_note = if routine {
        "\n- You are a scheduled routine worker (`PERCH_ROUTINE=1`). When done, call `report` with `finished: true` and `quiet: true` if nothing needs the boss's attention, or `finished: true, quiet: false` if something needs escalation (include the concise summary in your final message). After `report(finished: true)`, end your turn: Perch will automatically close your session."
    } else {
        ""
    };
    format!(
        "## Perch\n\
         You are worker \"{name}\" in {u}'s perch: several pi agents work in parallel, a boss agent coordinates them, and {u} talks to the boss. Your brief: {}\n\n\
         - The brief says where the work lives. Use absolute paths and cd there in your bash commands. If your session did not start in that project, read its AGENTS.md and HANDOFF.md yourself: they are only loaded automatically from the start directory.\n\
         - {u}'s dashboard shows one line per worker, written only by you with `report`. Report right away with a plan of 3-8 milestones and `where` (your main working folder), then whenever you finish a milestone or your headline changes meaningfully, at least every 20-30 minutes of work. A good headline is concrete and current, with numbers when there are any (\"tile sweep 14/22, best 201.4 tokens/s\"), not \"working on optimization\".\n\
         - When the whole task is done, close it out first with the worker-closeout skill (~/.pi/agent/skills/worker-closeout/SKILL.md): commit by filename, remove artifacts, leave it reproducible, stop what you started; ask the boss before deleting anything that can't be regenerated. Then call `report` with finished: true and a headline that says what you delivered and where. The boss checks the close-out and ends you.\n\
         - While a `job` or subagent of yours runs and nothing else is left, end your turn: its finish message wakes you, and perch tells the boss of your stop only if you are still idle after it ended.\n\
         - Messages starting with \"[boss\" come from the boss: follow them like instructions from {u}. Anything else typed into your session is {u} directly, and wins over the boss.\n\
         - Messages from the boss (and its answers) reach you only between your tool calls, never during a running command. Wait on events instead of `sleep`-polling (end your turn for notifying jobs/subagents, or use `job wait` / `agent-browser wait`), and keep any blocking command at most 10 minutes so the boss can still reach you.\n\
         - Use `ask_boss` for decisions or information you cannot get yourself; decide what you reasonably can on your own. After asking, keep working on whatever does not depend on the answer. If nothing is left, end your turn: the answer arrives as a message.\n\
         - Don't stop to ask whether to continue. Keep going until the brief is done or you are blocked.{routine_note}",
        paths.brief(name).display()
    )
}

/// Says it waits for a wake-up from its own work: a job's or subagent's finish message, or named
/// jobs, runs, lanes, builds, tests ... (scripts/waiting_re.py in perch-boss-efficiency mirrors it).
fn says_it_waits(tail: &str) -> bool {
    perch_core::re!(r"(?i)\b(finish(ed)?|completion|done|end) (message|notice|notification)s?\b|\b(wakes?|will wake|wake) me\b|\bwait(ing|s)? (for|on|until) (the |its |my |a |both |all )?[^.\n]{0,40}?\b(jobs?|runs?|lanes?|subagents?|builds?|replays?|benchmarks?|bench|tests?|suites?|trials?)\b").is_match(tail)
}

/// Waits on the boss or the user, or ends with a question: the boss must hear of it at once.
fn waits_on_boss(tail: &str) -> bool {
    perch_core::re!(r"(?i)\byour (go|ok|okay|call|decision|answer|approval|reply)\b|\bwait(ing|s)? (for|on) (you|the user|user|the boss|boss)\b|\?\s*$").is_match(tail)
}

/// Broader wait check used only to decide whether a mid-turn boss message went unaddressed.
fn still_waiting_for_boss(last: &str) -> bool {
    waits_on_boss(last)
        || perch_core::re!(r"(?i)\b(awaiting|waiting\s+(?:for|on)|blocked\s+on)\b[^.\n]{0,35}\b(boss|go|approval|answer|reply|decision|confirmation)\b")
            .is_match(last)
}

/// True when `tail` mentions an already-answered question ID alongside waiting/blocked wording.
fn mentions_waiting_for_ref(tail: &str, ref_id: &str) -> bool {
    if !tail.contains(ref_id) {
        return false;
    }
    perch_core::re!(r"(?i)\b(wait(ing|s)?|await(ing|s)?|pending|blocked|go|answer|approval|reply|decision)\b")
        .is_match(tail)
}

/// True when a substantive boss tell (>= 3 distinct meaningful keywords >= 5 chars) has zero
/// keyword overlap with the worker's final reply. Short acknowledgements ("ok", "keep going")
/// have fewer than 3 keywords and return false.
fn has_no_keyword_overlap(msg_text: &str, tail: &str) -> bool {
    const STOP: &[&str] = &[
        "about", "after", "again", "already", "because", "before", "being", "between", "carry",
        "check", "could", "doing", "first", "going", "great", "hello", "looks", "other", "please",
        "right", "should", "since", "still", "thank", "thanks", "their", "there", "these", "thing",
        "think", "those", "under", "using", "where", "which", "while", "worker", "would",
    ];
    let mut keywords: Vec<String> = Vec::new();
    for raw in msg_text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let tok = raw.trim_matches(|c: char| c == '_' || c == '-').to_lowercase();
        if tok.chars().count() < 5 || !tok.chars().any(|c| c.is_alphabetic()) {
            continue;
        }
        if STOP.contains(&tok.as_str()) || keywords.iter().any(|k| k == &tok) {
            continue;
        }
        keywords.push(tok);
    }
    if keywords.len() < 3 {
        return false;
    }
    let tail_lower = tail.to_lowercase();
    keywords.iter().all(|k| !tail_lower.contains(k.as_str()))
}

/// A boss answer or tell delivered while the worker was already mid-turn (`!is_idle`).
/// If the worker reports `stopped`/`finished` without evidently addressing it, Perch re-delivers
/// it once (idempotent via `WorkerState::redelivered`).
#[derive(Debug, Clone)]
struct MidTurnBossMsg {
    id: String,
    kind: MsgKind,
    ref_id: Option<String>,
    raw_text: String,
    body: String,
    images: Vec<String>,
    urgent: bool,
    landed: bool,
    tools_after: u32,
    reported_after: bool,
    finished_after: bool,
}

impl MidTurnBossMsg {
    fn appears_unaddressed(
        &self,
        tail: &str,
        last: &str,
        was_finished: bool,
        has_pending: bool,
    ) -> bool {
        if has_pending {
            // Worker has an open ask_boss question: only re-deliver if it explicitly says it is
            // still waiting on THIS already-answered ref_id.
            return self.kind == MsgKind::Answer
                && self
                    .ref_id
                    .as_deref()
                    .is_some_and(|r| mentions_waiting_for_ref(tail, r));
        }
        if still_waiting_for_boss(last) {
            return true;
        }
        match self.kind {
            MsgKind::Answer => self
                .ref_id
                .as_deref()
                .is_some_and(|r| mentions_waiting_for_ref(tail, r)),
            MsgKind::Message => {
                if was_finished {
                    !self.finished_after || has_no_keyword_overlap(&self.raw_text, tail)
                } else {
                    self.tools_after > 0
                        && !self.reported_after
                        && has_no_keyword_overlap(&self.raw_text, tail)
                }
            }
            _ => false,
        }
    }
}

fn env_ms(key: &str, unit_ms: f64, default: f64) -> u64 {
    let v = std::env::var(key).ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(default);
    (v * unit_ms).max(0.0) as u64
}

/// A `stopped` notice held back from the boss while the worker waits on its own background work.
#[derive(Debug)]
pub struct Held {
    msg: Msg,
    no_progress: u32,
    since: u64,
    /// A job or subagent of the worker was seen running since the stop.
    owned: bool,
    /// When none was running any more.
    gone_at: Option<u64>,
    next_check: u64,
}

const HOLD_CHECK_MS: u64 = 15_000;

#[derive(Debug, Default)]
pub struct WorkerState {
    pub reported: bool,
    pub finished: bool,
    pub quiet: bool,
    pub stopped_by_boss: bool,
    /// The last user message came from the user, not from the boss or perch.
    pub driven_by_user: bool,
    pub no_progress: u32,
    pub recovery_note: Option<(u64, String)>,
    /// The last stop, not yet sent: the worker waits on its own job or subagent, whose finish
    /// message wakes it (and then this is dropped). Sent if it is still idle after that work ended.
    pub held: Option<Held>,
    /// Where its jobs and subagents are recorded (`Dirs::from_env` on first use).
    pub dirs: Option<Dirs>,
    /// Host job broker socket captured when `dirs` is initialized from env (sandboxed workers hide
    /// `~/.local/state/agent-job` and systemd units, so `owns_work` asks the broker).
    pub job_socket: Option<std::path::PathBuf>,
    /// Boss answers/tells delivered while the worker was mid-turn in the current run.
    mid_turn_boss: Vec<MidTurnBossMsg>,
    /// Message IDs already re-delivered once by the unaddressed-message safety net.
    redelivered: HashSet<String>,
}

impl WorkerState {
    pub fn on_started(
        &mut self,
        rt: &RuntimeState,
        prev: Option<&Status>,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        if rt.has_ui {
            cmds.push(BridgeCommand::SetStatus {
                key: "perch".into(),
                text: Some(format!("perch worker {}", rt.name)),
            });
        }
        if let Some(p) = prev
            && p.state == State::Dead
        {
            let why = p.error.as_deref().unwrap_or("unknown");
            let text = format!(
                "[perch] Your previous pi died and you were restarted. Why: {why}. \
                 Check where you were and carry on. Don't walk into the same wall: run memory-hungry commands under a limit, \
                 e.g. systemd-run --user --scope -q -p MemoryMax=8G -- <cmd>."
            );
            self.recovery_note = Some((now + 1500, text));
        }
    }

    /// Running jobs and subagents of this worker on this machine.
    fn owns_work(&mut self, rt: &RuntimeState) -> bool {
        if self.dirs.is_none() {
            self.dirs = Some(Dirs::from_env());
            if self.job_socket.is_none()
                && std::env::var_os("PERCH_JOB_STATE").is_none_or(|v| v.is_empty())
            {
                self.job_socket = std::env::var_os("PERCH_JOB_SOCKET")
                    .filter(|v| !v.is_empty())
                    .map(std::path::PathBuf::from);
            }
        }
        let dirs = self.dirs.as_ref().unwrap();
        let b = background::waking(&rt.paths, dirs, &rt.name);
        if b.jobs + b.queued_jobs + b.subagents > 0 {
            return true;
        }
        if let Some(ref sock) = self.job_socket
            && let Ok(jb) = perch_core::jobd::request_waking(sock)
        {
            return jb.jobs + jb.queued_jobs > 0;
        }
        false
    }

    /// A new turn started (a finish message, the boss, the user): a held stop is moot.
    pub fn on_turn(&mut self) {
        self.reported = false;
        self.held = None;
        self.mid_turn_boss.clear();
    }

    /// Top-level tool started during the current run.
    pub fn on_tool_start(&mut self, tool_name: &str) {
        if tool_name == "report" {
            return;
        }
        for m in &mut self.mid_turn_boss {
            if m.landed {
                m.tools_after = m.tools_after.saturating_add(1);
            }
        }
    }

    fn check_held(&mut self, rt: &mut RuntimeState, now: u64) {
        if self.held.as_ref().is_none_or(|h| now < h.next_check) {
            return;
        }
        let owns = self.owns_work(rt);
        let Some(h) = self.held.as_mut() else { return };
        h.next_check = now + HOLD_CHECK_MS;
        if owns {
            h.owned = true;
            h.gone_at = None;
            return;
        }
        let gone = *h.gone_at.get_or_insert(now);
        // Its work ended: the finish message has a grace period to start a turn. Only said it waits
        // (e.g. on a job on another machine): an hour.
        let due = if h.owned {
            gone + env_ms("PERCH_HOLD_GRACE_S", 1000.0, 120.0)
        } else {
            h.since + env_ms("PERCH_HOLD_SAID_MIN", 60_000.0, 60.0)
        };
        if now < due {
            return;
        }
        let Some(mut h) = self.held.take() else { return };
        self.no_progress = h.no_progress;
        let mins = now.saturating_sub(h.since) / 60_000;
        if let Some(m) = h.msg.meta.as_mut() {
            m.insert("heldMin".into(), json!(mins));
        }
        let _ = send_msg(&rt.paths, BOSS, h.msg);
    }

    pub fn tick(&mut self, rt: &mut RuntimeState, now: u64, cmds: &mut Vec<BridgeCommand>) {
        self.check_held(rt, now);
        if self.recovery_note.as_ref().is_some_and(|(due, _)| now >= *due)
            && let Some((_, text)) = self.recovery_note.take()
        {
            rt.deliver(&text, false, &[], now, cmds);
        }
    }

    pub fn on_message_end(&mut self, role: &str, text: &str) {
        if role != "user" {
            return;
        }
        for m in &mut self.mid_turn_boss {
            if !m.landed && crate::runtime::lands(text, &m.body) {
                m.landed = true;
            }
        }
        self.driven_by_user = !(text.starts_with("[boss") || text.starts_with("[perch]"));
        if self.driven_by_user {
            self.no_progress = 0;
        }
    }

    pub fn handle_message(
        &mut self,
        rt: &mut RuntimeState,
        msg: &Msg,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        let urgent = msg.urgent.unwrap_or(false);
        let imgs = msg.images.as_deref().unwrap_or(&[]);
        match msg.kind {
            MsgKind::Message => {
                let prefix = if msg.from == "user" { "[perch]" } else { "[boss]" };
                let body = format!("{prefix} {}", msg.text);
                if !rt.is_idle
                    && !self.redelivered.contains(&msg.id)
                    && !self.mid_turn_boss.iter().any(|m| m.id == msg.id)
                {
                    self.mid_turn_boss.push(MidTurnBossMsg {
                        id: msg.id.clone(),
                        kind: msg.kind,
                        ref_id: None,
                        raw_text: msg.text.clone(),
                        body: body.clone(),
                        images: imgs.to_vec(),
                        urgent,
                        landed: false,
                        tools_after: 0,
                        reported_after: false,
                        finished_after: false,
                    });
                }
                rt.deliver(&body, urgent, imgs, now, cmds);
            }
            MsgKind::Answer => {
                if let Some(ref mut st) = rt.status {
                    if let Some(ref r) = msg.ref_id {
                        st.pending.retain(|q| q != r);
                    }
                    rt.save(true, now);
                }
                let r = msg.ref_id.as_deref().unwrap_or("?");
                let body = format!("[boss answers {r}] {}", msg.text);
                if !rt.is_idle
                    && !self.redelivered.contains(&msg.id)
                    && !self.mid_turn_boss.iter().any(|m| m.id == msg.id)
                {
                    self.mid_turn_boss.push(MidTurnBossMsg {
                        id: msg.id.clone(),
                        kind: msg.kind,
                        ref_id: msg.ref_id.clone(),
                        raw_text: msg.text.clone(),
                        body: body.clone(),
                        images: imgs.to_vec(),
                        urgent,
                        landed: false,
                        tools_after: 0,
                        reported_after: false,
                        finished_after: false,
                    });
                }
                rt.deliver(&body, urgent, imgs, now, cmds);
            }
            MsgKind::Notify => {
                rt.deliver(&format!("[perch] {}", msg.text), urgent, &[], now, cmds);
            }
            MsgKind::Stop => {
                self.stopped_by_boss = rt.abort(cmds);
            }
            MsgKind::End => {
                self.held = None;
                rt.ending = true;
                rt.set_state(State::Stopped, None, now, cmds);
                cmds.push(BridgeCommand::Shutdown);
            }
            _ => {}
        }
    }

    pub fn on_settled(
        &mut self,
        rt: &mut RuntimeState,
        aborted: bool,
        text: &str,
        error: Option<String>,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        if rt.status.is_none() {
            return;
        }
        let was_finished = self.finished;
        let was_quiet = self.quiet;
        self.finished = false;
        self.quiet = false;
        let mut mid_turn = std::mem::take(&mut self.mid_turn_boss);
        if self.stopped_by_boss || aborted {
            self.stopped_by_boss = false;
            rt.set_state(State::Idle, None, now, cmds);
            return;
        }
        if let Some(err) = error {
            rt.set_state(State::Error, Some(Some(err.clone())), now, cmds);
            let _ = send_msg(&rt.paths, BOSS, Msg::new(&rt.name, MsgKind::Error, err));
            return;
        }
        let skip = text.chars().count().saturating_sub(1500);
        let tail: String = text.chars().skip(skip).collect();
        let last: String = tail.chars().skip(tail.chars().count().saturating_sub(600)).collect();
        let has_pending = rt.status.as_ref().is_some_and(|s| !s.pending.is_empty());

        if !self.driven_by_user && !mid_turn.is_empty() {
            for m in &mut mid_turn {
                if !m.landed
                    && rt
                        .session_texts_cache
                        .iter()
                        .any(|st| crate::runtime::lands(&st.text, &m.body))
                {
                    m.landed = true;
                }
            }
            let to_redeliver: Vec<MidTurnBossMsg> = mid_turn
                .into_iter()
                .filter(|m| {
                    m.landed
                        && !self.redelivered.contains(&m.id)
                        && m.appears_unaddressed(&tail, &last, was_finished, has_pending)
                })
                .collect();
            if !to_redeliver.is_empty() {
                rt.set_state(State::Working, None, now, cmds);
                for m in to_redeliver {
                    self.redelivered.insert(m.id.clone());
                    write_receipt(
                        &rt.paths,
                        &rt.name,
                        &m.id,
                        "redelivered",
                        Some("landed mid-turn, appeared unaddressed on settle".into()),
                    );
                    let body = format!(
                        "[perch] Re-delivering boss message that landed mid-turn (appears unaddressed; ignore if already handled):\n{}",
                        m.body
                    );
                    rt.deliver(&body, m.urgent, &m.images, now, cmds);
                }
                return;
            }
        }

        if was_finished {
            let headline = rt
                .status
                .as_ref()
                .map(|s| s.headline.clone())
                .unwrap_or_default();
            if rt.routine {
                if !was_quiet {
                    let text = format!("{headline}\n\nLast message:\n{tail}");
                    let _ = send_msg(&rt.paths, BOSS, Msg::new(&rt.name, MsgKind::Done, text));
                }
                perch_core::dead::record_end_intent(&rt.paths, &rt.name, now);
                self.held = None;
                rt.ending = true;
                rt.set_state(State::Stopped, None, now, cmds);
                cmds.push(BridgeCommand::Shutdown);
                return;
            }
            rt.set_state(State::Done, None, now, cmds);
            let text = format!("{headline}\n\nLast message:\n{tail}");
            let _ = send_msg(&rt.paths, BOSS, Msg::new(&rt.name, MsgKind::Done, text));
            return;
        }
        if has_pending {
            rt.set_state(State::Asking, None, now, cmds);
            return;
        }
        rt.set_state(State::Idle, None, now, cmds);
        if self.driven_by_user {
            return;
        }
        let no_progress = if self.reported {
            0
        } else {
            self.no_progress.saturating_add(1)
        };
        let mut meta = serde_json::Map::new();
        meta.insert("noProgress".into(), serde_json::json!(no_progress));
        let text = if tail.is_empty() {
            "(no text)".into()
        } else {
            tail
        };
        let settled = Msg {
            meta: Some(meta),
            ..Msg::new(&rt.name, MsgKind::Settled, text)
        };
        // Waiting on its own job or subagent (or saying so), not on the boss: the finish message
        // wakes the worker, so the boss hears of this stop only if it is still idle after that.
        if !waits_on_boss(&last) {
            let owned = self.owns_work(rt);
            if owned || says_it_waits(&last) {
                self.held = Some(Held { msg: settled, no_progress, since: now, owned, gone_at: None, next_check: now + HOLD_CHECK_MS });
                return;
            }
        }
        self.no_progress = no_progress;
        let _ = send_msg(&rt.paths, BOSS, settled);
    }

    pub fn execute_tool(
        &mut self,
        rt: &mut RuntimeState,
        tool_name: &str,
        params: &serde_json::Value,
        now: u64,
    ) -> Result<String, String> {
        match tool_name {
            "report" => {
                let headline = params
                    .get("headline")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing string parameter `headline`".to_string())?;
                let finished_param = params
                    .get("finished")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let quiet_param = params
                    .get("quiet")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let where_param = params
                    .get("where")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().chars().take(200).collect::<String>())
                    .filter(|s| !s.is_empty());

                let Some(ref st) = rt.status else {
                    return Err("perch is not running in this session".into());
                };
                let milestones: Vec<String> = match params.get("milestones").and_then(|v| v.as_array()) {
                    Some(arr) => arr
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect(),
                    None => st.milestones.clone(),
                };
                let mut completed: i64 = match params.get("completed").and_then(|v| v.as_f64()) {
                    Some(n) => n.round() as i64,
                    None => {
                        if params.get("milestones").is_some() {
                            0
                        } else {
                            st.completed as i64
                        }
                    }
                };
                if finished_param {
                    completed = milestones.len() as i64;
                }
                let completed = completed.clamp(0, milestones.len() as i64) as usize;

                rt.update(now, |st| {
                    st.headline = headline.trim().chars().take(200).collect();
                    st.milestones = milestones;
                    st.completed = completed;
                    if let Some(w) = where_param {
                        st.where_dir = Some(w);
                    }
                });
                self.reported = true;
                self.no_progress = 0;
                for m in &mut self.mid_turn_boss {
                    if m.landed {
                        m.reported_after = true;
                        if finished_param {
                            m.finished_after = true;
                        }
                    }
                }
                if finished_param {
                    self.finished = true;
                    self.quiet = quiet_param;
                }
                Ok(if finished_param {
                    "Reported as finished. End your turn.".into()
                } else {
                    "Reported.".into()
                })
            }
            "ask_boss" => {
                let question = params
                    .get("question")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing string parameter `question`".to_string())?;
                let context = params
                    .get("context")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                if rt.status.is_none() {
                    return Err("perch is not running in this session".into());
                }
                let ref_id = gen_id("q");
                let text = match context {
                    Some(ctx) => format!("{question}\n\nContext: {ctx}"),
                    None => question.to_string(),
                };
                send_msg(
                    &rt.paths,
                    BOSS,
                    Msg {
                        ref_id: Some(ref_id.clone()),
                        ..Msg::new(&rt.name, MsgKind::Question, text)
                    },
                )
                .map_err(|e| format!("send to boss failed: {e}"))?;
                rt.update(now, |st| st.pending.push(ref_id.clone()));
                Ok(format!(
                    "Sent to the boss as {ref_id}. Keep working on anything that does not depend on the answer; if nothing is left, end your turn. The answer arrives as a message starting with [boss answers {ref_id}]."
                ))
            }
            "schedule" => {
                if rt.status.is_none() {
                    return Err("perch is not running in this session".into());
                }
                let action = params
                    .get("action")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if params.get("at").is_some() || params.get("every").is_some() || params.get("message").is_some() {
                            "create"
                        } else if params.get("id").is_some() {
                            "cancel"
                        } else {
                            "list"
                        }
                    });
                let sub_args: Vec<String> = match action {
                    "list" => vec!["list".into()],
                    "cancel" => {
                        let id = params
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| "missing string parameter `id` for cancel".to_string())?;
                        vec!["cancel".into(), id.to_string()]
                    }
                    "create" => {
                        let at = params
                            .get("at")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        let every = params
                            .get("every")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        let label = params
                            .get("label")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        let message = params
                            .get("message")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| "missing string parameter `message`".to_string())?
                            .to_string();
                        if at.is_empty() == every.is_empty() {
                            return Err("provide exactly one of `at` or `every`".into());
                        }
                        vec!["create".into(), at, every, label, message]
                    }
                    other => return Err(format!("unknown schedule action `{other}` (use create, list, or cancel)")),
                };
                if let Some(sock) = std::env::var_os("PERCH_JOB_SOCKET").filter(|v| !v.is_empty()) {
                    let reply = perch_core::jobd::request_schedule(std::path::Path::new(&sock), sub_args)?;
                    if reply.status == 0 {
                        Ok(reply.stdout.trim().to_string())
                    } else {
                        let err = reply.stderr.trim();
                        Err(if err.is_empty() {
                            format!("schedule broker failed (exit {})", reply.status)
                        } else {
                            err.to_string()
                        })
                    }
                } else {
                    perch_core::schedule::execute_worker_op(&rt.paths, &rt.name, &sub_args, now)
                }
            }
            _ => Err(format!("unknown worker tool `{tool_name}`")),
        }
    }
}

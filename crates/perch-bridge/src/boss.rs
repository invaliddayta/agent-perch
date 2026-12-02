//! Boss role engine: 12 tools, system prompt, status widget, chat bridge, late mail,
//! worker table, transcript reader, and message routing.

use crate::protocol::*;
use crate::runtime::RuntimeState;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use perch_core::fs_util::{gen_id, read_json, read_jsonl, read_text, write_json};
use perch_core::launch::{resume, spawn_worker, SpawnRequest};
use perch_core::node::{kill_remote_or_local_session, load_nodes, node_lines};
use perch_core::paths::Paths;
use perch_core::store::{
    append_chat, boss_archive_after_ms, file_note, image_mime_for_path, image_note, is_archived_after,
    is_valid_media_name, keep_file, list_agents, live_status, load_guidance, load_settings,
    mailbox, open_questions, recent_mail, save_image, send_msg, user_name, worker_menu,
};
use perch_core::tmux::kill_session;
use perch_types::*;
use regex::Regex;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

pub fn ago(ms: u64, now: u64) -> String {
    let s = now.saturating_sub(ms) / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", (s as f64 / 60.0).round() as u64)
    } else if s < 86_400 {
        format!("{}h", (s as f64 / 3600.0).round() as u64)
    } else {
        format!("{}d", (s as f64 / 86_400.0).round() as u64)
    }
}

pub fn cut(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn kind_label(kind: MsgKind) -> &'static str {
    match kind {
        MsgKind::Message => "tell",
        MsgKind::Answer => "answer",
        MsgKind::Notify => "notify",
        MsgKind::Notice => "notice",
        MsgKind::Question => "question",
        MsgKind::Settled => "settled",
        MsgKind::Done => "done",
        MsgKind::Error => "error",
        MsgKind::User => "user",
        MsgKind::Tap => "tap",
        MsgKind::UserAnswer => "user_answer",
        MsgKind::Adopted => "adopted",
        MsgKind::Stop => "stop",
        MsgKind::End => "end",
        MsgKind::Settings => "settings",
    }
}

/// Human description of where a queued/picked/held message to a worker currently sits.
pub fn where_is(m: &Mail, s: &Status, now: u64) -> String {
    where_is_at(m, s, now, true)
}

/// `where_is`; with `busy` false it leaves out the worker's current tool and its age (prompt text must not tick).
fn where_is_at(m: &Mail, s: &Status, now: u64, busy: bool) -> String {
    let off = matches!(s.state, State::Dead | State::Stopped);
    if m.state == "held" {
        return format!(
            "held for {}'s next run (its run was interrupted in its terminal)",
            s.name
        );
    }
    if s.state == State::Offline {
        return format!(
            "waits here: {}; it lands when the node is back",
            s.offline.as_deref().unwrap_or("its node is offline")
        );
    }
    if off {
        let loc = if m.state == "queued" {
            "in its inbox"
        } else {
            "taken, not landed"
        };
        return format!(
            "{loc}; {}'s pi is {}: resume delivers it",
            s.name,
            s.state.as_str()
        );
    }
    if m.state == "queued" {
        return "in its inbox, not picked up yet".into();
    }
    let busy = match s.tool.as_ref().filter(|_| busy) {
        Some(t) => {
            let det = t
                .detail
                .as_deref()
                .map(|d| format!(" ({})", cut(d, 60)))
                .unwrap_or_default();
            format!("; it is in {} since {}{det}", t.name, ago(t.since, now))
        }
        None => String::new(),
    };
    format!("in its pi's queue, lands after its current tool calls{busy}")
}

pub fn mail_detail(paths: &Paths, s: &Status, now: u64) -> String {
    let mut out: Vec<String> = mailbox(paths, &s.name)
        .into_iter()
        .map(|m| {
            format!(
                "- {} {}, sent {} ago: {}. \"{}\"",
                kind_label(m.kind),
                m.id,
                ago(m.ts, now),
                where_is(&m, s, now),
                cut(&m.text, 80)
            )
        })
        .collect();
    for r in recent_mail(paths, &s.name, 4)
        .into_iter()
        .filter(|r| r.landed.is_some() || r.dropped.is_some())
    {
        let lbl = if r.kind == "message" {
            "tell"
        } else {
            r.kind.as_str()
        };
        if let Some(landed) = r.landed {
            let delay = landed.saturating_sub(r.ts) / 1000;
            out.push(format!(
                "- ✓ {lbl} {} landed {} ago, {delay}s after it was sent",
                r.id,
                ago(landed, now)
            ));
        } else if let Some(why) = r.dropped {
            out.push(format!("- ✗ {lbl} {} not delivered: {why}", r.id));
        }
    }
    if out.is_empty() {
        String::new()
    } else {
        format!("Messages to {}:\n{}", s.name, out.join("\n"))
    }
}

pub fn late_min() -> f64 {
    std::env::var("PERCH_LATE_MIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10.0)
}

/// Messages from the boss that have waited longer than `PERCH_LATE_MIN` minutes, each reported once.
pub fn late_mail(paths: &Paths, now: u64) -> String {
    let after = (late_min() * 60_000.0).max(0.0) as u64;
    let told: HashSet<String> = read_json::<Vec<String>>(&paths.late())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut keep: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for n in list_agents(paths) {
        if n == BOSS {
            continue;
        }
        let Some(s) = live_status(paths, &n) else {
            continue;
        };
        for m in mailbox(paths, &n) {
            if m.from != BOSS {
                continue;
            }
            if told.contains(&m.id) {
                keep.push(m.id.clone());
                continue;
            }
            if now.saturating_sub(m.ts) < after {
                continue;
            }
            keep.push(m.id.clone());
            lines.push(format!(
                "- {} to {n} ({}, sent {} ago): {}. \"{}\"",
                kind_label(m.kind),
                m.id,
                ago(m.ts, now),
                where_is(&m, &s, now),
                cut(&m.text, 100)
            ));
        }
    }
    if !lines.is_empty() || keep.len() != told.len() {
        let _ = write_json(&paths.late(), &keep);
    }
    if lines.is_empty() {
        String::new()
    } else {
        let mins = (after as f64 / 60_000.0).round() as u64;
        format!(
            "Not landed after {mins}+ min:\n{}\nA message to a busy worker lands when its current command ends. If it can't wait, `stop` the worker: the message is then delivered at once.",
            lines.join("\n")
        )
    }
}

/// One line per worker for the `workers` tool (with ages and cost); workers ended over
/// `PERCH_BOSS_ARCHIVE_HOURS` ago are counted in a trailing summary unless `all` is true.
pub fn worker_table(paths: &Paths, all: bool, now: u64) -> String {
    table(paths, all, now, false)
}

/// The boss prompt's copy of the table: no ages, no cost, no current tool. pi appends every changed
/// prompt section to the context again, so this text changes only when something real does
/// (state, headline, milestones, questions, errors, undelivered mail).
pub fn stable_worker_table(paths: &Paths, now: u64) -> String {
    table(paths, false, now, true)
}

/// The live background work of these workers on this machine (`job run` jobs, plus local async
/// subagents). Not for the stable prompt table: jobs start and end often, and every change there
/// re-sends the section.
fn background_of(paths: &Paths, workers: &[&Status]) -> std::collections::HashMap<String, Background> {
    let dirs = perch_core::background::Dirs::from_env();
    let local: Vec<&str> = workers.iter().filter(|s| s.node.is_none()).map(|s| s.name.as_str()).collect();
    let remote: std::collections::HashSet<&str> = workers.iter().filter(|s| s.node.is_some()).map(|s| s.name.as_str()).collect();
    let mut out = perch_core::background::all(paths, &dirs, &local);
    if !remote.is_empty() {
        perch_core::background::count_jobs(&dirs.job_state, dirs.job_units.as_deref(), &remote, &mut out);
    }
    out
}

/// "waiting on job mk2-route (running 1h), job train (queued (GPU) 5m), 2 subagents" (idle) or
/// "background: …" (busy); `None` without background work.
fn background_note(b: Option<&Background>, state: State, now: u64) -> Option<String> {
    let b = b?;
    let mut items: Vec<String> = b
        .job_list
        .iter()
        .map(|j| {
            let how = match (j.queued, j.gpu) {
                (false, _) => "running",
                (true, false) => "queued",
                (true, true) => "queued (GPU)",
            };
            format!("job {} ({how} {})", j.name, ago(j.since, now))
        })
        .collect();
    let more = (b.jobs + b.queued_jobs).saturating_sub(b.job_list.len() as u32);
    if more > 0 {
        items.push(format!("{more} more job{}", if more > 1 { "s" } else { "" }));
    }
    if b.subagents > 0 {
        items.push(format!("{} subagent{}", b.subagents, if b.subagents > 1 { "s" } else { "" }));
    }
    let lead = if state == State::Idle { "waiting on" } else { "background:" };
    (!items.is_empty()).then(|| format!("{lead} {}", items.join(", ")))
}

fn table(paths: &Paths, all: bool, now: u64, stable: bool) -> String {
    let questions = open_questions(paths);
    let u = user_name(&load_settings(paths));
    let everyone: Vec<Status> = list_agents(paths)
        .into_iter()
        .filter(|n| n != BOSS)
        .filter_map(|n| live_status(paths, &n))
        .collect();
    let workers: Vec<&Status> = everyone
        .iter()
        .filter(|s| all || !is_archived_after(s, &questions, now, boss_archive_after_ms()))
        .collect();
    let hidden = everyone.len() - workers.len();
    let bg = if stable { Default::default() } else { background_of(paths, &workers) };
    let more = if hidden > 0 {
        let hrs = (boss_archive_after_ms() as f64 / 3_600_000.0).round() as u64;
        format!(
            "\n(+{hidden} worker{} ended over {hrs} h ago, archived: `workers` with all lists them; resume, peek, tell and answer still work by name.)",
            if hidden > 1 { "s" } else { "" }
        )
    } else {
        String::new()
    };
    if workers.is_empty() {
        return if hidden > 0 {
            more.trim().to_string()
        } else {
            "(no workers yet)".to_string()
        };
    }
    let rows = workers
        .into_iter()
        .map(|s| {
            let qids: Vec<&str> = questions
                .iter()
                .filter(|q| q.worker.as_deref() == Some(s.name.as_str()))
                .map(|q| q.id.as_str())
                .collect();
            let ms = if s.milestones.is_empty() {
                String::new()
            } else {
                let next = s
                    .milestones
                    .get(s.completed)
                    .map(|n| format!(" (next: {n})"))
                    .unwrap_or_default();
                format!(" · {}/{}{next}", s.completed, s.milestones.len())
            };
            let mut extra_parts = Vec::new();
            if !s.pending.is_empty() {
                extra_parts.push(format!("waiting on you for {}", s.pending.join(", ")));
            }
            if !qids.is_empty() {
                extra_parts.push(format!("{u} asked: {}", qids.join(", ")));
            }
            if let Some(ref err) = s.error {
                extra_parts.push(format!("error: {}", cut(err, 120)));
            }
            if let Some(n) = background_note(bg.get(&s.name), s.state, now) {
                extra_parts.push(n);
            }
            let mail = mailbox(paths, &s.name);
            if let Some(m) = mail.first() {
                let age = if stable {
                    m.id.clone()
                } else {
                    format!("{} ago", ago(m.ts, now))
                };
                extra_parts.push(format!(
                    "{} message{} not landed (oldest: {} {age}, {})",
                    mail.len(),
                    if mail.len() > 1 { "s" } else { "" },
                    kind_label(m.kind),
                    where_is_at(m, s, now, !stable)
                ));
            }
            let extra = if extra_parts.is_empty() {
                String::new()
            } else {
                format!(" · {}", extra_parts.join("; "))
            };
            let node_tag = s
                .node
                .as_deref()
                .map(|n| format!(" (on {n})"))
                .unwrap_or_default();
            let id_tag = s
                .identity
                .as_ref()
                .map(|id| format!(" [{id}]"))
                .unwrap_or_default();
            let offline_tag = s
                .offline
                .as_deref()
                .map(|o| format!(" ({o})"))
                .unwrap_or_default();
            let when = if stable {
                String::new()
            } else {
                format!(" · updated {} ago · ${:.2}", ago(s.updated, now), s.cost)
            };
            format!(
                "- {}{id_tag}{node_tag}: {}{offline_tag} · {}{ms}{when} · {}{extra}",
                s.name,
                s.state.as_str(),
                s.headline,
                s.model.as_deref().unwrap_or("?"),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{rows}{more}")
}

fn msg_text_from_json(msg: &serde_json::Value) -> String {
    match msg.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("text"))
            .filter_map(|c| c.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Last `n` messages of a worker's JSONL session, formatted compactly for `peek`.
pub fn transcript(file: Option<&str>, n: usize) -> String {
    let Some(file) = file else {
        return "(no session file)".into();
    };
    let entries: Vec<serde_json::Value> = read_jsonl::<serde_json::Value>(Path::new(file), None)
        .into_iter()
        .filter(|e| {
            e.get("type").and_then(|v| v.as_str()) == Some("message")
                && matches!(
                    e.get("message")
                        .and_then(|m| m.get("role"))
                        .and_then(|v| v.as_str()),
                    Some("user" | "assistant" | "toolResult")
                )
        })
        .collect();
    let start = entries.len().saturating_sub(n);
    let mut out = Vec::new();
    for e in &entries[start..] {
        let Some(m) = e.get("message") else {
            continue;
        };
        let when = e
            .get("timestamp")
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&Utc).format("%H:%M").to_string())
                    .or_else(|| {
                        v.as_u64()
                            .and_then(|ms| DateTime::<Utc>::from_timestamp_millis(ms as i64))
                            .map(|dt| dt.format("%H:%M").to_string())
                    })
            })
            .unwrap_or_default();
        match m.get("role").and_then(|v| v.as_str()) {
            Some("user") => out.push(format!("[{when}] USER: {}", cut(&msg_text_from_json(m), 700))),
            Some("assistant") => {
                let t = msg_text_from_json(m);
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    out.push(format!("[{when}] WORKER: {}", cut(trimmed, 1200)));
                }
                if let Some(arr) = m.get("content").and_then(|v| v.as_array()) {
                    for c in arr {
                        if c.get("type").and_then(|v| v.as_str()) == Some("toolCall") {
                            let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                            let args = c
                                .get("arguments")
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "{}".into());
                            out.push(format!("  → {name} {}", cut(&args, 220)));
                        }
                    }
                }
                if m.get("stopReason").and_then(|v| v.as_str()) == Some("error") {
                    let err = m.get("errorMessage").and_then(|v| v.as_str()).unwrap_or("");
                    out.push(format!("  ✗ error: {}", cut(err, 300)));
                }
            }
            _ => {
                let raw = msg_text_from_json(m);
                let lines: Vec<&str> = raw.trim().split('\n').collect();
                let is_err = m.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
                let sym = if is_err { "✗" } else { "←" };
                let more = if lines.len() > 1 {
                    format!(" (+{} lines)", lines.len() - 1)
                } else {
                    String::new()
                };
                out.push(format!("  {sym} {}{more}", cut(lines.first().copied().unwrap_or(""), 200)));
            }
        }
    }
    if out.is_empty() {
        "(empty)".into()
    } else {
        out.join("\n")
    }
}

/// The boss's static prompt section (`perch`): its instructions, the guidance and the model
/// catalogue. It changes only when the settings do; the live part is `boss_workers_section`.
pub fn boss_prompt(paths: &Paths) -> String {
    let settings = load_settings(paths);
    let u = user_name(&settings);
    let node_section = if load_nodes(paths).is_empty() {
        String::new()
    } else {
        "\nDevices (nodes): `spawn` with `node` starts a worker on another device instead of here; it then reports, asks and gets messages like any worker. Only a node that is on accepts one. Paths in its brief are that device's own (its home, its own checkouts), and it can't read this machine's files: put what it needs into the brief. While a node is on, `perch node ssh <node> '<command>'` runs a command there (with the node key; plain ssh is refused). Its workers show offline while it is off or unreachable; messages to them wait and land when it is back. Add or remove a device on request with `perch node add|rm|list`; adding one = node.sh on the device (it prints the add line), see README.md (Remote Nodes) and docs/ARCHITECTURE.md. The nodes and their state are listed with the workers.\n".to_string()
    };
    let rules_note = if paths.rules().is_file() {
        format!(
            " {u}'s standing rules live in one file, ~/.perch/RULES.md: briefs link to it (\"Read ~/.perch/RULES.md first\") instead of copying rules into the brief, so they never drift."
        )
    } else {
        String::new()
    };

    format!(
        "## Perch\n\
         You are the boss of {u}'s perch. Several pi workers, each an interactive pi in its own tmux session, work on {u}'s projects in parallel. {u} talks only to you. You keep the workers moving: answer their questions, unblock and correct them, check their work, and start new workers when {u} wants something done. You have the normal tools too: read any worker's files, run commands, look at results yourself before you answer.\n\n\
         Messages reach you as user messages:\n\
         - \"[{u}] ...\" is {u} in the dashboard chat. Your final reply is shown there. Talk like a colleague: short, concrete, no filler. If images were sent, you see them in the message, and a last line \"[image attached: <path>]\" names their files; to pass one to a worker, put that path in `tell`'s images. Other files (PDF, text, office documents, archives, audio, mail ...) come as lines \"[file attached: <path> (<type>, <size>)]\": open them with read or bash as their type needs; to pass one on, put its path in `tell`'s or `answer`'s files.\n\
         - \"[{u} tapped <worker>]\" means {u} wants to know where that worker stands. Use the worker table (section \"Perch: workers\") and `peek` if needed. Answer in 2-5 sentences: progress, what it is doing now, anything blocking or worth knowing.\n\
         - \"[{u} answers <qid> about <worker>] ...\" is the answer to a question you asked. Pass it to the worker with `answer` (if the worker asked) or `tell`, in your own words with the context it needs.\n\
         - Open questions to {u} show as cards on the dashboard until they are closed. When {u} answers one in the chat instead of with its buttons, or one becomes moot, close it at once with `close_question`, then act on the answer.\n\
         - \"[<worker> asks <qid>] ...\" is a worker's question. Answer it yourself with `answer` whenever you can; check files or peek first if that helps. Use `ask_user` only when you judge the call to be {u}'s (see guidance below).\n\
         - \"[<worker> stopped] ...\" means it ended its turn without asking or finishing. Decide: push it on with `tell`, review its work, or leave it if it is legitimately waiting. If noProgress is 3 or more, do not push again; find out why, and ask {u} if you cannot fix it. Perch holds a stop back while the worker waits on its own running background task or subagent, or says it waits for its finish message: that notice wakes the worker, not you, and you only hear of the stop if the worker is still idle once it ends.\n\
         - \"[<worker> finished] ...\" means it reported the task done. Workers close out before reporting finished (changes committed cleanly by filename, temporary artifacts removed, work reproducible, started background processes stopped). Check that and the result if it is cheap, then `end` it with close_tmux in the same turn. Leave it running only if {u} still has to accept the result or something is missing (then `tell` it what); an ended worker can be resumed later. Do not report to {u} unless asked to.\n\
         - \"[<worker> failed] ...\" means its run ended in an error, often a provider error: tell it to continue if the error looks transient. If it says its pi is gone (killed, crashed, out of memory), the rule is: was its work finished? Then `end` it (no resume needed; this works on a dead worker and moves it to ended). Unfinished? Bring it back with `resume` and tell it what happened, so it does not walk into the same wall. The message says which of the two it is. An `end` you sent yourself never shows up as a failure.\n\
         - \"[perch] ...\" is perch itself, e.g. that a message to a worker has not landed after 10 minutes (decide whether it can wait; `stop` delivers it at once), or a one-line FYI that {u}'s media review feedback was delivered directly to the source worker (no action needed unless it fell back to you).\n\
         - \"[<worker> adopted] ...\" means {u} put an already running pi session under perch. It writes its own brief and reports; nothing to do unless something looks off.\n\
         - Messages without one of these prefixes are {u} typing directly into your terminal.\n\n\
         Only your replies to {u}'s own messages reach the chat. After handling worker messages, end with at most one short line; only your terminal shows it. Your tool calls (answer, tell, spawn, ask_user, ...) appear in the chat as one-line activity notes, so write their text so that it reads well there.\n\n\
         {u}'s guidance on when to involve them:\n\
         {}\n\n\
         Starting workers: `spawn` with a brief a capable engineer could start cold from: the goal, where the work lives (absolute paths), task-specific constraints, what done looks like.{rules_note} Workers start in {} and find their own way.\n\n\
         Worker sandboxes (`spawn`'s `identity`, default `none`): workers run inside a `bwrap` guardrail sandbox (`none`: empty `$HOME` tmpfs exposing configured workspace roots, dev toolchains, and restricted `~/.perch`/`~/.pi` — a guardrail against accidental host changes, not a hardened boundary against hostile code; plus any custom profiles configured in `~/.perch/sandboxes.json`). Use `host` (unsandboxed) ONLY for infra/system workers that need host service restarts, deployments, or system upkeep.\n\
         Worker models: {u}'s catalogue below lists the models you may start workers on, each with its thinking level and {u}'s note on what it is good for. Pick the model for each worker yourself, by the task and those notes; when no note clearly fits, leave `model` out and the worker gets the default. A model or thinking level {u} names wins over the catalogue.\n\
         {}\n\
         {node_section}",
        load_guidance(paths),
        "~",
        worker_menu(&settings),
    )
}

/// The boss's live prompt section (`perch_workers`): nodes, workers and open questions, in text that
/// changes only when something real changes, so pi does not append a new copy on every wake.
pub fn boss_workers_section(paths: &Paths, now: u64) -> String {
    let u = user_name(&load_settings(paths));
    let nlines = node_lines(paths);
    let nodes = if nlines.is_empty() {
        String::new()
    } else {
        format!("Devices (nodes):\n{nlines}\n\n")
    };
    let qs = open_questions(paths);
    let open_qs_section = if qs.is_empty() {
        String::new()
    } else {
        let items = qs
            .iter()
            .map(|q| {
                format!(
                    "- {} ({}): {}",
                    q.id,
                    q.worker.as_deref().unwrap_or("general"),
                    cut(&q.question, 160)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("\nOpen questions to {u}:\n{items}")
    };
    format!(
        "## Perch: workers\n{nodes}Workers right now (ages and cost: `workers`):\n{}{open_qs_section}",
        stable_worker_table(paths, now)
    )
}


fn seg(fg: &str, text: String) -> WidgetSegment {
    WidgetSegment {
        fg: fg.into(),
        text,
    }
}

pub fn boss_widget_lines(paths: &Paths, columns: usize, now: u64) -> Vec<WidgetLine> {
    let qs = open_questions(paths);
    let u = user_name(&load_settings(paths));
    let workers: Vec<Status> = list_agents(paths)
        .into_iter()
        .filter(|n| n != BOSS)
        .filter_map(|n| live_status(paths, &n))
        .filter(|s| !is_archived_after(s, &qs, now, boss_archive_after_ms()))
        .collect();
    let width = columns.saturating_sub(2).max(40);
    let mut lines = Vec::new();
    for s in workers {
        let needs = qs.iter().any(|q| q.worker.as_deref() == Some(s.name.as_str()));
        let state_str = if needs { "needs you" } else { s.state.as_str() };
        let fg = if needs {
            "warning"
        } else {
            match s.state {
                State::Working => "success",
                State::Asking | State::Done => "accent",
                State::Error | State::Dead => "error",
                State::Idle | State::Stopped | State::Offline => "dim",
            }
        };
        let ms = if !s.milestones.is_empty() {
            format!(" {}/{}", s.completed, s.milestones.len())
        } else {
            String::new()
        };
        let head = format!("● {:<14} {:<9}{:<5} ", s.name, state_str, ms);
        let max_hl = width.saturating_sub(head.chars().count()).max(10);
        lines.push(WidgetLine {
            segments: vec![seg(fg, head), seg("muted", cut(&s.headline, max_hl))],
        });
    }
    let general = qs.iter().filter(|q| q.worker.is_none()).count();
    if general > 0 {
        let text = format!("● {general} question(s) for {u}");
        lines.push(WidgetLine {
            segments: vec![seg("warning", text)],
        });
    }
    if lines.is_empty() {
        lines.push(WidgetLine {
            segments: vec![seg("dim", "perch: no workers".into())],
        });
    }
    lines
}

/// JSON Schema definitions for all 12 boss tools.
pub fn boss_tool_defs(paths: &Paths) -> Vec<ToolDef> {
    let nodes = load_nodes(paths)
        .into_iter()
        .map(|n| n.name)
        .collect::<Vec<_>>()
        .join(", ");
    let node_list = if nodes.is_empty() {
        "none yet".to_string()
    } else {
        nodes
    };
    let images_schema = json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Image files to pass along (absolute paths, e.g. from \"[image attached: ...]\"). The worker sees them as images."
    });
    let files_schema = json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Other files to pass along (absolute paths, e.g. from \"[file attached: ...]\", or any file of yours). Copied into perch's files/ (and onto the worker's device); the worker gets a \"[file attached: <path> ...]\" line it can read."
    });

    vec![
        ToolDef {
            name: "workers".into(),
            label: "Workers".into(),
            description: "List workers with state, headline, milestones, cost and open questions. Workers ended over an hour ago are archived and only counted, unless all is true.".into(),
            prompt_snippet: "List workers and their current state".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "all": { "type": "boolean", "description": "Also list archived workers (ended over an hour ago)." }
                }
            }),
        },
        ToolDef {
            name: "peek".into(),
            label: "Peek".into(),
            description: "Look into a worker: its status, milestones, brief, and the last messages of its session (its own words, tool calls and results).".into(),
            prompt_snippet: "Read a worker's status, brief and recent session".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "messages": { "type": "number", "description": "How many recent messages to show (default 16)." }
                },
                "required": ["name"]
            }),
        },
        ToolDef {
            name: "tell".into(),
            label: "Tell worker".into(),
            description: "Send a worker an instruction or information. It arrives as a message starting with [boss], right after the worker's current step (its running tool calls), before its next model request. `workers` and `peek` show messages that have not landed yet; after 10 minutes you get a [perch] notice.".into(),
            prompt_snippet: "Send a worker an instruction".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "message": { "type": "string" },
                    "urgent": { "type": "boolean" },
                    "images": images_schema,
                    "files": files_schema
                },
                "required": ["name", "message"]
            }),
        },
        ToolDef {
            name: "answer".into(),
            label: "Answer worker".into(),
            description: "Answer a worker's question (by its id).".into(),
            prompt_snippet: "Answer a worker's question".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "question_id": { "type": "string" },
                    "answer": { "type": "string" },
                    "images": images_schema,
                    "files": files_schema
                },
                "required": ["name", "question_id", "answer"]
            }),
        },
        ToolDef {
            name: "close_question".into(),
            label: "Close question".into(),
            description: "Close one of your open questions to the user, so its card leaves the dashboard. Use it when they answered in the chat instead of with the card, or when the question became moot.".into(),
            prompt_snippet: "Close a question to the user that was answered in chat or is moot".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question_id": { "type": "string" },
                    "summary": { "type": "string", "description": "The answer in a few words, or why the question is moot." },
                    "moot": { "type": "boolean", "description": "true if nobody needs an answer any more." }
                },
                "required": ["question_id", "summary"]
            }),
        },
        ToolDef {
            name: "ask_user".into(),
            label: "Ask the user".into(),
            description: "Put a question to the user on the dashboard. Use it for calls that are theirs to make. Returns at once; the answer arrives later as [<user> answers <id> about <worker>].".into(),
            prompt_snippet: "Ask the user a question on the dashboard".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "Short and self-contained; often read on a phone." },
                    "worker": { "type": "string", "description": "The worker it is about, if any." },
                    "options": { "type": "array", "items": { "type": "string" }, "description": "2-4 short answer buttons, if the answer is a choice." },
                    "context": { "type": "string", "description": "One or two sentences of background, your recommendation if you have one." }
                },
                "required": ["question"]
            }),
        },
        ToolDef {
            name: "tell_user".into(),
            label: "Tell the user".into(),
            description: "Post a message in the user's chat without being asked. Only when they asked to be told about something, or for something they must know now.".into(),
            prompt_snippet: "Post an unprompted message in the user's chat".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "worker": { "type": "string" }
                },
                "required": ["text"]
            }),
        },
        ToolDef {
            name: "spawn".into(),
            label: "Spawn worker".into(),
            description: "Start a new worker: an interactive pi in its own tmux session, started in the start directory from the settings, that reads the brief you write.".into(),
            prompt_snippet: "Start a new worker with a brief".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Short lowercase name, also the tmux session name: letters, digits, dashes." },
                    "brief": { "type": "string", "description": if paths.rules().is_file() {
                        "Markdown brief: goal, where the work lives (absolute paths), task-specific constraints, a link to ~/.perch/RULES.md (the user's standing rules; never copy them), what done looks like."
                    } else {
                        "Markdown brief: goal, where the work lives (absolute paths), task-specific constraints, what done looks like."
                    } },
                    "model": { "type": "string", "description": "provider/id from the worker model catalogue in your prompt, picked by the task and the catalogue's notes. Leave it out for the default." },
                    "thinking": { "type": "string", "description": "Thinking level (off, minimal, low, medium, high, xhigh, max). Only if the user asked for one; otherwise the catalogue's level for that model applies." },
                    "node": { "type": "string", "description": format!("Start it on this device instead of here (see Devices in your prompt). Nodes: {node_list}.") },
                    "identity": { "type": "string", "enum": perch_core::identity::available_profiles(paths), "description": "Sandbox profile for the worker (default: none; custom profiles live in ~/.perch/sandboxes.json). Use 'host' (unsandboxed) only for infra/deploy/system workers." },
                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Opt into strict workspace mounts for a broker-backed none worker, with these existing worktrees/directories writable. With no paths, the worker retains writable compatibility code roots." }
                },
                "required": ["name", "brief"]
            }),
        },
        ToolDef {
            name: "resume".into(),
            label: "Resume worker".into(),
            description: "Start a worker again whose pi is gone (dead: killed, crashed, out of memory) or that was ended. It continues its own conversation, in its tmux session.".into(),
            prompt_snippet: "Restart a dead or ended worker in its own conversation".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }),
        },
        ToolDef {
            name: "stop".into(),
            label: "Stop worker".into(),
            description: "Abort a worker's current run (like pressing Escape). The worker stays open and keeps its conversation.".into(),
            prompt_snippet: "Abort a worker's current run".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }),
        },
        ToolDef {
            name: "end".into(),
            label: "End worker".into(),
            description: "Shut a worker down when its work is over. Its conversation is kept; with close_tmux its tmux session is closed too.".into(),
            prompt_snippet: "Shut a worker down".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "close_tmux": { "type": "boolean" }
                },
                "required": ["name"]
            }),
        },
        ToolDef {
            name: "schedule".into(),
            label: "Schedule".into(),
            description: "Create, list, cancel, or manually fire durable scheduled reminders, recurring messages, or recurring routine spawns (stored in ~/.perch/schedule.json, surviving reboots).".into(),
            prompt_snippet: "Create, list, cancel, or run scheduled messages and routines".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["create", "list", "cancel", "run"], "description": "Action to perform (default: create if at/every/spawn_brief is set, else list)." },
                    "target": { "type": "string", "description": "Target worker name, \"boss\", or routine prefix name (for spawn)." },
                    "at": { "type": "string", "description": "One-off fire time: ISO local time, \"08:15\", \"tomorrow 08:15\", or relative like \"+2h\"." },
                    "every": { "type": "string", "description": "Recurring systemd OnCalendar spec, e.g. \"*-*-* 08:30:00\" or \"*-*-* 08:30:00; *-*-* 17:30:00\"." },
                    "message": { "type": "string", "description": "Message to deliver (or short description for spawn entries)." },
                    "label": { "type": "string", "description": "Optional human-readable label." },
                    "id": { "type": "string", "description": "Schedule ID (or label) for cancel/run, or custom ID for create." },
                    "catch_up": { "type": "boolean", "description": "For recurring entries: catch up a missed run after downtime (default true; set false for periodic monitoring routines)." },
                    "grace_sec": { "type": "number", "description": "Override missed-fire grace window in seconds before adding a \"LATE by X:\" prefix (default 7200)." },
                    "spawn_brief": { "type": "string", "description": "Path to a brief.md file to make this a recurring `spawn` routine instead of a message." },
                    "node": { "type": "string", "description": format!("Node for spawn routine (Nodes: {node_list}).") },
                    "identity": { "type": "string", "enum": perch_core::identity::available_profiles(paths), "description": "Sandbox profile for spawn routine." },
                    "model": { "type": "string", "description": "Model provider/id for spawn routine." },
                    "thinking": { "type": "string", "description": "Thinking level for spawn routine." },
                    "keep_runs": { "type": "number", "description": "Number of completed routine run folders to retain." },
                    "gpu": { "type": "boolean", "description": "If true, skip firing during GPU quiet hours or gpu-quiet.lock." },
                    "quiet_hours": { "type": "string", "description": "Quiet hours window for spawn routine, e.g. \"22:30-08:00\"." },
                    "all": { "type": "boolean", "description": "For list: also include completed one-off entries." },
                    "force": { "type": "boolean", "description": "For run: bypass quiet-hours / overlap guards." }
                }
            }),
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingKill {
    pub due: u64,
    pub target: String,
    pub agent: String,
    pub end_ts: u64,
}

#[derive(Debug, Default)]
pub struct BossState {
    pub user_waiting: bool,
    pub tapped: Option<String>,
    pub columns: usize,
    pub last_widget_tick: u64,
    pub last_late_tick: u64,
    pub available_models: Vec<AvailableModel>,
    /// Delayed tmux kills requested by `end(close_tmux: true)`.
    pub pending_kills: Vec<PendingKill>,
}

impl BossState {
    pub fn new(columns: usize) -> Self {
        Self {
            columns: if columns > 0 { columns } else { 100 },
            ..Default::default()
        }
    }

    pub fn write_models(&self, paths: &Paths, now: u64) {
        if self.available_models.is_empty() {
            return;
        }
        let _ = write_json(
            &paths.models(),
            &ModelsFile {
                updated: now,
                models: self.available_models.clone(),
            },
        );
    }

    pub fn handle_message(
        &mut self,
        rt: &mut RuntimeState,
        msg: &Msg,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        let u = user_name(&load_settings(&rt.paths));
        let (from, r) = (&msg.from, msg.ref_id.as_deref().unwrap_or("?"));
        let text = match msg.kind {
            MsgKind::User => {
                let mut text = format!("[{u}] {}", msg.text);
                let qs = open_questions(&rt.paths);
                if !qs.is_empty() {
                    let list = qs
                        .iter()
                        .map(|q| format!("{} \"{}\"", q.id, cut(&q.question, 80)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    text.push_str(&format!(
                        "\n(Open questions to {u}: {list}. If this message answers one or makes it moot, call close_question for it.)"
                    ));
                }
                let imgs = msg.images.as_deref().unwrap_or(&[]);
                return rt.deliver(&text, true, imgs, now, cmds);
            }
            MsgKind::Tap => {
                self.tapped = msg.worker.clone();
                let w = msg.worker.as_deref().unwrap_or("?");
                return rt.deliver(&format!("[{u} tapped {w}]"), true, &[], now, cmds);
            }
            MsgKind::UserAnswer => {
                let w = msg.worker.as_deref().unwrap_or("general");
                format!("[{u} answers {r} about {w}] {}", msg.text)
            }
            MsgKind::Question => format!("[{from} asks {r}] {}", msg.text),
            MsgKind::Settled => {
                let no_prog = msg
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("noProgress"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let held = msg
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("heldMin"))
                    .and_then(|v| v.as_u64())
                    .map(|m| format!(" Held back {m} min while it waited on its own job or subagent; it is still idle."))
                    .unwrap_or_default();
                format!(
                    "[{from} stopped] noProgress={no_prog}.{held} Its last message:\n{}",
                    msg.text
                )
            }
            MsgKind::Done => format!("[{from} finished] {}", msg.text),
            MsgKind::Error => format!("[{from} failed] {}", msg.text),
            MsgKind::Adopted => {
                let w = msg.worker.as_deref().unwrap_or(from);
                format!("[{w} adopted] {}", msg.text)
            }
            MsgKind::Notice | MsgKind::Notify => format!("[perch] {}", msg.text),
            MsgKind::Settings => {
                self.write_models(&rt.paths, now);
                cmds.push(BridgeCommand::RefreshModels);
                return;
            }
            MsgKind::Message | MsgKind::Answer | MsgKind::Stop | MsgKind::End => return,
        };
        rt.deliver(&text, false, &[], now, cmds);
    }

    pub fn on_message_end(
        &mut self,
        paths: &Paths,
        role: &str,
        text: &str,
        images: &[ImageData],
        stop_reason: Option<&str>,
    ) {
        let trimmed = text.trim();
        if role == "user" {
            let u = regex::escape(&user_name(&load_settings(paths)));
            let matches = |pat: String| Regex::new(&pat).is_ok_and(|r| r.is_match(trimmed));
            let from_perch = format!(
                r"^\[(perch\]|{u} answers |[a-z0-9][a-z0-9-]* (asks|stopped|finished|failed|adopted)\b)"
            );
            if matches(format!(r"^\[{u}( tapped [^\]]+)?\]")) {
                self.user_waiting = true;
            } else if !matches(from_perch) && (!trimmed.is_empty() || !images.is_empty()) {
                self.user_waiting = true;
                let saved: Vec<String> = images
                    .iter()
                    .filter_map(|img| {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(&img.data)
                            .ok()?;
                        save_image(paths, &bytes, &img.mime_type).ok()
                    })
                    .collect();
                let _ = append_chat(
                    paths,
                    ChatLine {
                        via: Some("terminal".into()),
                        images: (!saved.is_empty()).then_some(saved),
                        ..chat_line("user", trimmed.to_string(), None, None)
                    },
                );
            }
        } else if role == "assistant"
            && self.user_waiting
            && stop_reason == Some("stop")
            && !trimmed.is_empty()
        {
            let line = chat_line("boss", trimmed.to_string(), self.tapped.take(), None);
            let _ = append_chat(paths, line);
            self.user_waiting = false;
        }
    }

    pub fn on_settled(
        &mut self,
        rt: &mut RuntimeState,
        error: Option<String>,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        if let Some(err) = error {
            rt.set_state(State::Error, Some(Some(err.clone())), now, cmds);
            if self.user_waiting {
                let text = format!("I hit an error and stopped: {}", cut(&err, 300));
                let _ = append_chat(&rt.paths, chat_line("boss", text, None, None));
            }
        } else {
            rt.set_state(State::Idle, None, now, cmds);
        }
        self.user_waiting = false;
    }

    /// A delayed `close_tmux` kill fires only if the worker was not resumed since `end_ts`
    /// (by boss, Web UI, CLI, or review feedback) and no new pi run started at or after `end_ts`.
    fn should_fire_pending_kill(paths: &Paths, k: &PendingKill) -> bool {
        if perch_core::dead::read_end_intent_ts(paths, &k.agent) != Some(k.end_ts) {
            return false;
        }
        if live_status(paths, &k.agent).is_some_and(|s| s.started >= k.end_ts) {
            return false;
        }
        true
    }

    pub fn tick(&mut self, rt: &mut RuntimeState, now: u64, cmds: &mut Vec<BridgeCommand>) {
        // Pending delayed tmux kills from `end(close_tmux: true)`
        let (due, later): (Vec<_>, Vec<_>) = self.pending_kills.drain(..).partition(|k| now >= k.due);
        self.pending_kills = later;
        for k in due {
            if !Self::should_fire_pending_kill(&rt.paths, &k) {
                continue;
            }
            kill_remote_or_local_session(&rt.paths, &k.target, |s| {
                let _ = kill_session(s);
            });
        }

        // Widget refresh every 3s in TUI mode
        if rt.has_ui
            && rt.mode.as_deref() == Some("tui")
            && now.saturating_sub(self.last_widget_tick) >= 3000
        {
            self.last_widget_tick = now;
            cmds.push(BridgeCommand::SetWidget {
                key: "perch".into(),
                lines: boss_widget_lines(&rt.paths, self.columns, now),
            });
        }

        // Late mail check
        let late_interval = (60_000.0_f64).min((late_min() * 30_000.0).max(1000.0)) as u64;
        if now.saturating_sub(self.last_late_tick) >= late_interval {
            self.last_late_tick = now;
            let text = late_mail(&rt.paths, now);
            if !text.is_empty() {
                let _ = send_msg(&rt.paths, BOSS, Msg::new("perch", MsgKind::Notice, text));
            }
        }
    }

    /// Execute one of the 12 boss tools.
    pub fn execute_tool(
        &mut self,
        paths: &Paths,
        tool_name: &str,
        params: &serde_json::Value,
        available_models: Option<&[AvailableModel]>,
        now: u64,
    ) -> Result<String, String> {
        let need = |name: &str| -> Result<Status, String> {
            match live_status(paths, name) {
                Some(s) if name != BOSS => Ok(s),
                _ => {
                    let others: Vec<String> =
                        list_agents(paths).into_iter().filter(|n| n != BOSS).collect();
                    let list = if others.is_empty() {
                        "none".to_string()
                    } else {
                        others.join(", ")
                    };
                    Err(format!("no worker named \"{name}\". Workers: {list}"))
                }
            }
        };
        let req_str = |k: &str| -> Result<String, String> {
            params
                .get(k)
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .ok_or_else(|| format!("missing string parameter `{k}`"))
        };
        let act = |text: String, worker: &str| {
            let _ = append_chat(paths, chat_line("act", text, Some(worker.into()), None));
        };

        match tool_name {
            "workers" => {
                let all = params.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                Ok(worker_table(paths, all, now))
            }
            "peek" => {
                let name = req_str("name")?;
                let messages = params
                    .get("messages")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.min(60) as usize)
                    .unwrap_or(16);
                let s = need(&name)?;
                let ms = s
                    .milestones
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        let sym = if i < s.completed {
                            "✓"
                        } else if i == s.completed {
                            "▸"
                        } else {
                            " "
                        };
                        format!("{sym} {m}")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut parts = vec![
                    format!("{}: {} · {}", s.name, s.state.as_str(), s.headline),
                    format!(
                        "started {} ago · updated {} ago · ${:.2} · context {}% · {} {} · tmux {}",
                        ago(s.started, now),
                        ago(s.updated, now),
                        s.cost,
                        s.context.map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                        s.model.as_deref().unwrap_or("?"),
                        s.thinking.as_deref().unwrap_or(""),
                        s.tmux.as_deref().unwrap_or("?"),
                    ),
                ];
                if !s.pending.is_empty() {
                    parts.push(format!("open questions to you: {}", s.pending.join(", ")));
                }
                if let Some(n) = background_note(background_of(paths, &[&s]).get(&s.name), s.state, now) {
                    parts.push(n);
                }
                let md = mail_detail(paths, &s, now);
                if !md.is_empty() {
                    parts.push(md);
                }
                parts.push(if ms.is_empty() {
                    "No milestones reported.".into()
                } else {
                    format!("Milestones:\n{ms}")
                });
                let brief = read_text(&paths.brief(&name)).unwrap_or_else(|| "(none)".into());
                parts.push(format!(
                    "Brief ({}):\n{}",
                    paths.brief(&name).display(),
                    cut(&brief, 1500)
                ));
                parts.push(format!(
                    "Session tail ({}):\n{}",
                    s.session_file.as_deref().unwrap_or("?"),
                    transcript(s.session_file.as_deref(), messages)
                ));
                Ok(parts.join("\n\n"))
            }
            "tell" | "answer" => {
                let answer = tool_name == "answer";
                let name = req_str("name")?;
                let qid = if answer {
                    Some(req_str("question_id")?)
                } else {
                    None
                };
                let text = req_str(if answer { "answer" } else { "message" })?;
                let urgent = params
                    .get("urgent")
                    .and_then(|v| v.as_bool())
                    .filter(|_| !answer);
                need(&name)?;

                let media_dir = paths.media_dir();
                let (mut img_paths, mut img_names) = (Vec::new(), Vec::new());
                for item in params.get("images").and_then(|v| v.as_array()).into_iter().flatten() {
                    let f = item.as_str().unwrap_or("");
                    if image_mime_for_path(f).is_none() {
                        return Err(format!("{f}: not a png, jpg, webp or gif"));
                    }
                    let p = Path::new(f);
                    if !p.exists() {
                        return Err(format!("{f}: no such file"));
                    }
                    let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let name = if p.parent() == Some(media_dir.as_path()) && is_valid_media_name(base)
                    {
                        base.to_string()
                    } else {
                        let ext = f
                            .rsplit('.')
                            .next()
                            .unwrap_or("png")
                            .to_ascii_lowercase()
                            .replace("jpeg", "jpg");
                        let generated = format!("{}.{ext}", gen_id("i"));
                        let _ = fs::create_dir_all(&media_dir);
                        fs::copy(p, paths.media(&generated)).map_err(|e| format!("{f}: {e}"))?;
                        generated
                    };
                    img_paths.push(paths.media(&name).to_string_lossy().into_owned());
                    img_names.push(name);
                }
                let (mut file_paths, mut chat_files) = (Vec::new(), Vec::new());
                for item in params.get("files").and_then(|v| v.as_array()).into_iter().flatten() {
                    let (kept_path, chat_file) = keep_file(paths, item.as_str().unwrap_or(""))?;
                    file_paths.push(kept_path.to_string_lossy().into_owned());
                    chat_files.push(chat_file);
                }

                let full_text = format!(
                    "{text}{}{}",
                    image_note(&img_paths),
                    file_note(&file_paths)
                );
                let kind = if answer {
                    MsgKind::Answer
                } else {
                    MsgKind::Message
                };
                let message = Msg {
                    ref_id: qid.clone(),
                    urgent,
                    images: (!img_paths.is_empty()).then_some(img_paths),
                    files: (!file_paths.is_empty()).then(|| file_paths.clone()),
                    ..Msg::new(BOSS, kind, full_text)
                };
                let sent =
                    send_msg(paths, &name, message).map_err(|e| format!("send failed: {e}"))?;
                let plus = |n: usize, what: &str| match n {
                    0 => String::new(),
                    1 => format!(" (+1 {what})"),
                    n => format!(" (+{n} {what}s)"),
                };
                let more = plus(img_names.len(), "image") + &plus(chat_files.len(), "file");
                let verb = if answer { "answered" } else { "told" };
                let line = format!("{verb} {name}: {}{more}", cut(&text, 140));
                let _ = append_chat(
                    paths,
                    ChatLine {
                        images: (!img_names.is_empty()).then_some(img_names),
                        files: (!chat_files.is_empty()).then_some(chat_files),
                        ..chat_line("act", line, Some(name.clone()), qid)
                    },
                );

                let when = match live_status(paths, &name) {
                    Some(s) if matches!(s.state, State::Dead | State::Stopped) => format!(
                        " {name}'s pi is {}; it gets the message when resumed.",
                        s.state.as_str()
                    ),
                    Some(Status { tool: Some(t), .. }) if now.saturating_sub(t.since) > 60_000 => {
                        let det = t
                            .detail
                            .as_deref()
                            .map(|d| format!(" ({})", cut(d, 60)))
                            .unwrap_or_default();
                        format!(
                            " {name} is in {} since {}{det}; the message lands when that ends.",
                            t.name,
                            ago(t.since, now)
                        )
                    }
                    _ => String::new(),
                };
                if answer {
                    return Ok(format!("Answer sent to {name} as {}.{when}", sent.id));
                }
                let files_note = if file_paths.is_empty() {
                    String::new()
                } else {
                    format!(" Files: {}.", file_paths.join(", "))
                };
                Ok(format!("Sent to {name} as {}{more}.{files_note}{when}", sent.id))
            }
            "close_question" => {
                let qid = req_str("question_id")?;
                let summary = req_str("summary")?;
                let moot = params.get("moot").and_then(|v| v.as_bool()).unwrap_or(false);
                let Some(mut q) = read_json::<Question>(&paths.question(&qid)) else {
                    let open: Vec<String> =
                        open_questions(paths).into_iter().map(|x| x.id).collect();
                    let list = if open.is_empty() {
                        "none".to_string()
                    } else {
                        open.join(", ")
                    };
                    return Err(format!("no question {qid}. Open: {list}"));
                };
                if let Some(ref ans) = q.answered {
                    return Ok(format!(
                        "{qid} was already closed ({}: {}).",
                        ans.how.as_deref().unwrap_or("answered"),
                        cut(&ans.text, 100)
                    ));
                }
                q.answered = Some(QuestionAnswer {
                    ts: now,
                    text: summary.clone(),
                    how: Some(if moot { "moot" } else { "chat" }.into()),
                });
                write_json(&paths.question(&q.id), &q).map_err(|e| e.to_string())?;
                let about = q
                    .worker
                    .as_deref()
                    .map(|w| format!(" about {w}"))
                    .unwrap_or_default();
                let text = format!("closed question{about}: {}", cut(&summary, 140));
                let _ = append_chat(paths, chat_line("act", text, q.worker, Some(q.id)));
                Ok(format!("Closed {qid}."))
            }
            "ask_user" => {
                let question = req_str("question")?;
                let worker = params
                    .get("worker")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                if let Some(ref w) = worker {
                    need(w)?;
                }
                let options = params.get("options").and_then(|v| v.as_array()).map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect::<Vec<_>>()
                });
                let q = Question {
                    id: gen_id("p"),
                    ts: now,
                    worker: worker.clone(),
                    question: question.clone(),
                    options,
                    context: params
                        .get("context")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string),
                    answered: None,
                };
                write_json(&paths.question(&q.id), &q).map_err(|e| e.to_string())?;
                let prefix = worker
                    .as_deref()
                    .map(|w| format!("{w}: "))
                    .unwrap_or_default();
                let line = chat_line("boss", format!("{prefix}{question}"), worker, Some(q.id.clone()));
                let _ = append_chat(paths, line);
                let u = user_name(&load_settings(paths));
                Ok(format!(
                    "Asked {u} as {}. The answer arrives as a message. Keep the worker busy with anything that does not depend on it.",
                    q.id
                ))
            }
            "tell_user" => {
                let text = req_str("text")?;
                let worker = params
                    .get("worker")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let _ = append_chat(paths, chat_line("boss", text, worker, None));
                Ok("Posted.".into())
            }
            "spawn" => {
                let req: SpawnRequest = serde_json::from_value(params.clone())
                    .map_err(|e| format!("invalid spawn params: {e}"))?;
                if let Some(avail) = available_models
                    && !avail.is_empty()
                {
                    self.available_models = avail.to_vec();
                    self.write_models(paths, now);
                }
                let known = &self.available_models;
                spawn_worker(
                    paths,
                    &req,
                    available_models.or((!known.is_empty()).then_some(known.as_slice())),
                )
            }
            "resume" => {
                let name = req_str("name")?;
                if name == BOSS {
                    return Err("that is you".into());
                }
                // A tmux kill still pending from `end(close_tmux)` must not hit the new session.
                let old_tmux = live_status(paths, &name).and_then(|s| s.tmux);
                let r = resume(paths, &name);
                if !r.ok {
                    return Err(r.error.unwrap_or_else(|| "resume failed".into()));
                }
                self.pending_kills.retain(|k| {
                    k.agent != name
                        && Some(&k.target) != old_tmux.as_ref()
                        && Some(&k.target) != r.session.as_ref()
                        && k.target != name
                });
                act(format!("resumed {name}"), &name);
                Ok(format!(
                    "Resuming {name} in tmux session {}. It reports in when it is up; tell it what happened.",
                    r.session.as_deref().unwrap_or(&name)
                ))
            }
            "stop" => {
                let name = req_str("name")?;
                need(&name)?;
                let _ = send_msg(paths, &name, Msg::new(BOSS, MsgKind::Stop, String::new()));
                act(format!("stopped {name}"), &name);
                Ok(format!("Stop sent to {name}."))
            }
            "end" => {
                let name = req_str("name")?;
                let close_tmux = params
                    .get("close_tmux")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let s = need(&name)?;
                if s.state == State::Stopped {
                    return Ok(format!("{name} was already ended."));
                }
                // The intent goes first: the SIGHUP or exit that follows must read as ended, not dead.
                perch_core::dead::record_end_intent(paths, &name, now);
                let _ = send_msg(paths, &name, Msg::new(BOSS, MsgKind::End, String::new()));
                if close_tmux && let Some(t) = s.tmux {
                    self.pending_kills.push(PendingKill {
                        due: now + 4000,
                        target: t,
                        agent: name.clone(),
                        end_ts: now,
                    });
                }
                act(format!("ended {name}"), &name);
                Ok(match s.state {
                    State::Dead => format!("{name}'s pi was already gone; it is ended now."),
                    _ => format!("{name} is shutting down."),
                })
            }
            "schedule" => {
                let opt_str = |k: &str| -> Option<String> {
                    params
                        .get(k)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                };
                let action = opt_str("action").unwrap_or_else(|| {
                    if params.get("at").is_some()
                        || params.get("every").is_some()
                        || params.get("spawn_brief").is_some()
                    {
                        "create".into()
                    } else if params.get("id").is_some() {
                        "cancel".into()
                    } else {
                        "list".into()
                    }
                });
                match action.as_str() {
                    "list" => {
                        let all = params.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                        let entries = perch_core::schedule::list_entries(paths, all);
                        Ok(perch_core::schedule::format_list(&entries, now))
                    }
                    "cancel" => {
                        let id = req_str("id")?;
                        let removed = perch_core::schedule::remove_entry(paths, &id, None)?;
                        let target = removed.target.clone();
                        let worker = (target != BOSS).then_some(target.clone());
                        let _ = append_chat(
                            paths,
                            chat_line("act", format!("cancelled schedule {} ({})", removed.id, target), worker, None),
                        );
                        Ok(format!("Cancelled schedule {} ({}).", removed.id, removed.target))
                    }
                    "run" => {
                        let id = req_str("id")?;
                        let force = params.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
                        let ev = perch_core::schedule::run_now(paths, &id, force, now)?;
                        let status = if ev.result.skipped { "skipped" } else if ev.result.ok { "ok" } else { "failed" };
                        Ok(format!(
                            "Triggered {}: {status} — {}",
                            ev.entry_id, ev.result.detail
                        ))
                    }
                    "create" => {
                        let target = req_str("target")?;
                        let label = opt_str("label");
                        let custom_id = opt_str("id");
                        let catch_up = params.get("catch_up").and_then(|v| v.as_bool()).unwrap_or(true);
                        let grace_sec = params
                            .get("grace_sec")
                            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)));
                        let at = opt_str("at");
                        let every = opt_str("every");
                        let spawn_brief = opt_str("spawn_brief");

                        let mut entry = if let Some(brief) = spawn_brief {
                            let ev = every.ok_or_else(|| "spawn schedule requires `every` (OnCalendar spec)".to_string())?;
                            let spec = ScheduleSpawn {
                                brief,
                                node: opt_str("node"),
                                identity: opt_str("identity"),
                                model: opt_str("model"),
                                thinking: opt_str("thinking"),
                                keep_runs: params
                                    .get("keep_runs")
                                    .and_then(|v| v.as_u64())
                                    .map(|n| n as u32),
                                gpu: params.get("gpu").and_then(|v| v.as_bool()).unwrap_or(false),
                                quiet_hours: opt_str("quiet_hours"),
                            };
                            let desc = opt_str("message").unwrap_or_else(|| format!("Spawn routine {target}"));
                            perch_core::schedule::add_spawn(
                                paths, &ev, &target, spec, &desc, label, catch_up, BOSS, now,
                            )?
                        } else {
                            let message = req_str("message")?;
                            match (at, every) {
                                (Some(w), None) => perch_core::schedule::add_one_off(
                                    paths, &w, &target, &message, label, grace_sec, BOSS, now,
                                )?,
                                (None, Some(ev)) => perch_core::schedule::add_recurring(
                                    paths, &ev, &target, &message, label, catch_up, grace_sec, BOSS, now,
                                )?,
                                _ => return Err("provide exactly one of `at` or `every`".into()),
                            }
                        };
                        if let Some(cid) = custom_id {
                            if cid.len() > 64
                                || !cid.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
                            {
                                return Err(format!("invalid schedule id {cid:?}"));
                            }
                            let _ = perch_core::schedule::remove_entry(paths, &entry.id, None);
                            entry.id = cid;
                            perch_core::schedule::upsert_entry(paths, entry.clone(), now)?;
                        }
                        let next = entry
                            .next_fire
                            .map(perch_core::schedule::fmt_local)
                            .unwrap_or_else(|| "?".into());
                        Ok(format!(
                            "Scheduled {} ({}) for {} at {next}.",
                            entry.id,
                            match entry.kind {
                                ScheduleKind::Message => "message",
                                ScheduleKind::Spawn => "spawn",
                            },
                            entry.target
                        ))
                    }
                    other => Err(format!("unknown schedule action `{other}` (use create, list, cancel, or run)")),
                }
            }
            _ => Err(format!("unknown boss tool `{tool_name}`")),
        }
    }
}

/// A chat line from `from`; `append_chat` stamps it.
fn chat_line(from: &str, text: String, worker: Option<String>, ref_id: Option<String>) -> ChatLine {
    ChatLine {
        from: from.into(),
        text,
        worker,
        ref_id,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perch_core::dead::{clear_end_intent, record_end_intent};
    use perch_core::fs_util::write_json;

    #[test]
    fn pending_kill_skips_when_resumed_cross_process_or_new_run_started() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let end_ts = 1_700_000_000_000;
        let k = PendingKill {
            due: end_ts + 4000,
            target: "macos:w1".into(),
            agent: "w1".into(),
            end_ts,
        };

        // Recorded end intent with old run still stopped/finishing -> kill allowed.
        record_end_intent(&paths, "w1", end_ts);
        let old_status: Status = serde_json::from_value(json!({
            "name": "w1", "role": "worker", "state": "idle", "headline": "",
            "milestones": [], "completed": 0, "started": end_ts - 60_000,
            "updated": end_ts - 1000, "heartbeat": end_ts - 1000, "pid": 999_999,
            "tmux": "macos:w1", "node": "macos"
        }))
        .unwrap();
        write_json(&paths.status("w1"), &old_status).unwrap();
        assert!(BossState::should_fire_pending_kill(&paths, &k));

        // Cross-process resume (e.g. Web UI / CLI / review feedback) clears end.json -> kill skipped.
        clear_end_intent(&paths, "w1");
        assert!(!BossState::should_fire_pending_kill(&paths, &k));

        // Even if end.json still existed, a new run whose `started >= end_ts` skips the kill.
        record_end_intent(&paths, "w1", end_ts);
        let mut new_status = old_status;
        new_status.started = end_ts + 500;
        write_json(&paths.status("w1"), &new_status).unwrap();
        assert!(!BossState::should_fire_pending_kill(&paths, &k));
    }
}

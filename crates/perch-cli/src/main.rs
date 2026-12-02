//! `perch`: the single binary for every command of the TS `bin/perch.ts`, `bin/install.ts`,
//! `bin/telemetry.ts` and `scripts/dictation-corpus.py`, plus the internal subcommands
//! (`web`, `ext-bridge`, `stt-worker`, `remote <op>`, `hw`).
//! Hand-rolled argument parsing (no clap): every command keeps the TS flags, texts and exit codes.

mod args;
mod node;
mod web;

use perch_core::Paths;
use perch_core::fs_util::is_running;
use perch_core::launch::{LaunchOptions, SpawnRequest, launch, resume, spawn_worker, write_run};
use perch_core::paths::{dictation_dir, telemetry_dir};
use perch_core::store::{
    append_chat, list_agents, live_status, load_settings, read_status, send_msg,
};
use perch_core::tmux::has_session;
use perch_types::{BOSS, ChatLine, ModelChoice, Msg, MsgKind, Role};
use std::io::{Read, Write};
use std::process::ExitCode;

/// The TS usage line (printed for no or an unknown command, exit 0), then the Rust-only commands.
const USAGE: &str = "usage: perch install | uninstall | boss | status | say <message> | notify <agent> <text> | at <when> <target> <msg> | every <cal> <target> <msg|--spawn brief> | schedule list|rm|run|log | review add|release | web | telemetry <host> [--from UTC] [--to UTC] [--csv] | runscripts | spawn <name> <brief> [--node N] | node add|rm|list|key|ssh";
const USAGE_MORE: &str = "       perch corpus list|play <id>|export <id> <name.wav>|manifest <name.jsonl> [--candidates] | hw | --version\n       internal: ext-bridge | stt-worker | remote hello|sync|launch|resume|kill|history";

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest) = match argv.split_first() {
        Some((c, r)) => (c.as_str(), r.to_vec()),
        None => ("", Vec::new()),
    };
    let code = run(cmd, rest);
    let _ = std::io::stdout().flush();
    ExitCode::from(code.clamp(0, 255) as u8)
}

fn run(cmd: &str, rest: Vec<String>) -> i32 {
    let paths = Paths::from_env();
    match cmd {
        "install" => {
            perch_core::install::install(&paths, &rest, &perch_core::node::app_root(), &std::env::current_exe().unwrap_or_else(|_| "perch".into()))
        }
        "uninstall" => perch_core::install::uninstall(&paths),
        "boss" => boss(&paths, &rest),
        "status" => {
            for s in list_agents(&paths).iter().filter_map(|n| live_status(&paths, n)) {
                let (state, done, all) = (s.state.as_str(), s.completed, s.milestones.len());
                println!("{:<16} {state:<8} {done}/{all}  {}", s.name, s.headline);
            }
            0
        }
        "say" => say(&paths, &rest),
        "notify" => notify(&paths, &rest),
        "at" => schedule_at(&paths, rest),
        "every" => schedule_every(&paths, rest),
        "schedule" => schedule_cmd(&paths, rest),
        "review" => review(&paths, &rest),
        "web" => web::run(&paths),
        "telemetry" => telemetry(&rest),
        "spawn" => spawn(&paths, rest),
        "identity-exec" => identity_exec(&paths, rest),
        "jobd-wrap" | "job-sandbox" | "job-payload" | "job-client" => job_command(&paths, cmd, rest),
        "node" => node::node_cmd(&paths, rest),
        "remote" => remote(&paths, &rest),
        "runscripts" => {
            for n in list_agents(&paths) {
                match write_run(&paths, &n) {
                    Ok(o) => {
                        let role = match o.role {
                            Role::Boss => "boss",
                            Role::Worker => "worker",
                        };
                        let session = o.session_file.as_deref().map(|f| format!(" (session {f})"));
                        let session = session.unwrap_or_default();
                        println!("{n:<16} {role} in {}{session}", o.start_dir);
                    }
                    Err(e) => eprintln!("{n}: could not write run.sh: {e}"),
                }
            }
            0
        }
        "ext-bridge" => {
            perch_bridge::run_stdio(paths);
            0
        }
        "stt-worker" => perch_stt::run_stt_worker(&rest),
        "corpus" | "dictation" => corpus(&rest),
        "hw" => {
            let opts = perch_hw::SampleOpts {
                cpu_prev_file: Some(paths.node_dir().join("cpu.prev")),
                gpu: perch_hw::GpuOpt::Sample,
                ..Default::default()
            };
            println!("{}", serde_json::to_string(&perch_hw::sample_hw(&opts)).unwrap_or_default());
            0
        }
        "--version" | "-V" | "version" => {
            println!("perch {} {}", env!("CARGO_PKG_VERSION"), perch_core::node::host_arch());
            0
        }
        _ => {
            println!("{USAGE}\n{USAGE_MORE}");
            0
        }
    }
}

/// Prints the result line to stdout (exit 0) or the error to stderr (exit 1).
fn finish(r: Result<String, String>) -> i32 {
    match r {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn describe(c: &ModelChoice) -> String {
    let model = if c.model.is_empty() { "pi's default model" } else { c.model.as_str() };
    if c.thinking.is_empty() { model.to_string() } else { format!("{model} · {}", c.thinking) }
}

fn read_stdin() -> String {
    let mut s = String::new();
    let _ = std::io::stdin().read_to_string(&mut s);
    s
}

/// Wait until names resolve (the network is up), at most `secs`.
fn online(secs: u64) {
    use std::net::ToSocketAddrs;
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < end {
        for host in ["api.anthropic.com", "api.openai.com", "github.com"] {
            if (host, 443).to_socket_addrs().is_ok_and(|mut a| a.next().is_some()) {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    println!("no network after {secs} s; starting the boss anyway");
}

fn boss(paths: &Paths, rest: &[String]) -> i32 {
    if rest.iter().any(|a| a == "--wait-online") {
        online(180);
    }
    let b = read_status(paths, BOSS);
    if let Some(b) = &b
        && is_running(b.pid, b.started)
    {
        println!("boss is running (pid {}): tmux attach -t {}", b.pid, b.tmux.as_deref().unwrap_or(BOSS));
        return 0;
    }
    let s = load_settings(paths);
    if b.is_some() {
        // Started before (e.g. before a reboot): same conversation, in the old tmux session if it is at a prompt.
        let r = resume(paths, BOSS);
        if !r.ok {
            eprintln!("{}", r.error.unwrap_or_default());
            return 1;
        }
        println!("boss resumed ({}): tmux attach -t {BOSS}", describe(&s.boss));
        return 0;
    }
    if has_session(BOSS) {
        eprintln!("a tmux session named {BOSS} exists but runs no perch boss");
        return 1;
    }
    let o = LaunchOptions {
        name: BOSS.into(),
        role: Role::Boss,
        choice: s.boss.clone(),
        start_dir: "~".into(),
        prompt: None,
        session_file: None,
        identity: None,
        routine: false,
    };
    let r = launch(paths, &o);
    if !r.ok {
        eprintln!("{}", r.error.unwrap_or_default());
        return 1;
    }
    println!("boss started ({}), home {}: tmux attach -t {BOSS}", describe(&s.boss), paths.root.display());
    0
}

fn say(paths: &Paths, rest: &[String]) -> i32 {
    let text = rest.join(" ").trim().to_string();
    if text.is_empty() {
        eprintln!("usage: perch say <message>");
        return 1;
    }
    let line = ChatLine { from: "user".into(), text: text.clone(), ..Default::default() };
    if let Err(e) = append_chat(paths, line)
        .and_then(|_| send_msg(paths, BOSS, Msg::new("user", MsgKind::User, &text)))
    {
        eprintln!("perch say: {e}");
        return 1;
    }
    0
}

fn notify(paths: &Paths, rest: &[String]) -> i32 {
    let to = rest.first().cloned().unwrap_or_default();
    let mut text = rest.get(1..).unwrap_or_default().join(" ").trim().to_string();
    if text.is_empty() || text == "-" {
        text = read_stdin().trim().to_string();
    }
    if to.is_empty() || text.is_empty() {
        eprintln!("usage: perch notify <agent> <text>   (text \"-\" or none: read stdin)");
        return 1;
    }
    let agents = list_agents(paths);
    if !agents.contains(&to) {
        eprintln!("perch notify: no agent named {to} (agents: {})", agents.join(", "));
        return 1;
    }
    let var = |k: &str| std::env::var(k).ok().filter(|s| !s.is_empty());
    let from = var("PERCH_NAME").or_else(|| var("PERCH_SESSION")).unwrap_or_else(|| "cli".into());
    let sent = send_msg(paths, &to, Msg::new(&from, MsgKind::Notify, &text));
    finish(sent.map(|m| m.id).map_err(|e| format!("perch notify: {e}")))
}

fn take_bool_flag(args: &mut Vec<String>, flag: &str) -> bool {
    if let Some(i) = args.iter().position(|s| s == flag) {
        args.remove(i);
        true
    } else {
        false
    }
}

fn cli_actor() -> String {
    let var = |k: &str| std::env::var(k).ok().filter(|s| !s.is_empty());
    var("PERCH_NAME").or_else(|| var("PERCH_SESSION")).unwrap_or_else(|| "cli".into())
}

fn run_brokered_schedule(sock: &std::ffi::OsStr, sub_args: Vec<String>) -> i32 {
    match perch_core::jobd::request_schedule(std::path::Path::new(sock), sub_args) {
        Ok(reply) => {
            print!("{}", reply.stdout);
            eprint!("{}", reply.stderr);
            reply.status
        }
        Err(e) => {
            eprintln!("perch schedule: {e}");
            1
        }
    }
}

fn valid_custom_id(id: &str) -> Result<String, String> {
    let id = id.trim();
    if id.is_empty()
        || id.len() > 64
        || !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid schedule id {id:?}: use lowercase letters, digits, '-' or '_'"));
    }
    Ok(id.to_string())
}

fn schedule_at(paths: &Paths, rest: Vec<String>) -> i32 {
    let mut a = rest;
    let label = args::take_flag(&mut a, "--label");
    let custom_id = args::take_flag(&mut a, "--id");
    let grace_sec = match args::take_flag(&mut a, "--grace-sec") {
        Some(raw) => match raw.parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => {
                eprintln!("perch at: --grace-sec must be a non-negative integer");
                return 2;
            }
        },
        None => None,
    };
    let when = a.first().cloned().unwrap_or_default();
    let target = a.get(1).cloned().unwrap_or_default();
    let mut message = a.get(2..).unwrap_or_default().join(" ").trim().to_string();
    if message == "-" {
        message = read_stdin().trim().to_string();
    }
    if when.is_empty() || target.is_empty() || message.is_empty() {
        eprintln!("usage: perch at <when> <target> <message> [--label L] [--id ID] [--grace-sec N]");
        return 1;
    }
    if let Some(sock) = std::env::var_os("PERCH_JOB_SOCKET").filter(|v| !v.is_empty()) {
        let self_name = std::env::var("PERCH_NAME").unwrap_or_default();
        if !self_name.is_empty() && target != self_name {
            eprintln!("perch at: sandboxed workers can only schedule for themselves ({self_name})");
            return 1;
        }
        return run_brokered_schedule(
            &sock,
            vec!["create".into(), when, String::new(), label.unwrap_or_default(), message],
        );
    }
    let now = perch_core::fs_util::now_ms();
    let res = (|| -> Result<String, String> {
        let mut entry = perch_core::schedule::add_one_off(
            paths,
            &when,
            &target,
            &message,
            label,
            grace_sec,
            &cli_actor(),
            now,
        )?;
        if let Some(cid) = custom_id {
            let cid = valid_custom_id(&cid)?;
            let _ = perch_core::schedule::remove_entry(paths, &entry.id, None);
            entry.id = cid;
            perch_core::schedule::upsert_entry(paths, entry.clone(), now)?;
        }
        let next = entry.next_fire.map(perch_core::schedule::fmt_local).unwrap_or_else(|| "?".into());
        Ok(format!("Scheduled {} for {} at {next}.", entry.id, entry.target))
    })();
    finish(res.map_err(|e| format!("perch at: {e}")))
}

fn schedule_every(paths: &Paths, rest: Vec<String>) -> i32 {
    let mut a = rest;
    let label = args::take_flag(&mut a, "--label");
    let custom_id = args::take_flag(&mut a, "--id");
    let spawn_brief = args::take_flag(&mut a, "--spawn");
    let node = args::take_flag(&mut a, "--node");
    let identity = args::take_flag(&mut a, "--identity");
    let model = args::take_flag(&mut a, "--model");
    let thinking = args::take_flag(&mut a, "--thinking");
    let quiet_hours = args::take_flag(&mut a, "--quiet-hours");
    let desc_flag = args::take_flag(&mut a, "--message");
    let keep_runs = match args::take_flag(&mut a, "--keep-runs") {
        Some(raw) => match raw.parse::<u32>() {
            Ok(v) if v >= 1 => Some(v),
            _ => {
                eprintln!("perch every: --keep-runs must be a positive integer");
                return 2;
            }
        },
        None => None,
    };
    let grace_sec = match args::take_flag(&mut a, "--grace-sec") {
        Some(raw) => match raw.parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => {
                eprintln!("perch every: --grace-sec must be a non-negative integer");
                return 2;
            }
        },
        None => None,
    };
    let no_catch_up = take_bool_flag(&mut a, "--no-catch-up");
    let gpu = take_bool_flag(&mut a, "--gpu");
    let every = a.first().cloned().unwrap_or_default();
    let target = a.get(1).cloned().unwrap_or_default();
    let tail_msg = a.get(2..).unwrap_or_default().join(" ").trim().to_string();

    if let Some(sock) = std::env::var_os("PERCH_JOB_SOCKET").filter(|v| !v.is_empty()) {
        if spawn_brief.is_some() {
            eprintln!("perch every: sandboxed workers cannot create spawn schedules");
            return 1;
        }
        let self_name = std::env::var("PERCH_NAME").unwrap_or_default();
        if !self_name.is_empty() && target != self_name {
            eprintln!("perch every: sandboxed workers can only schedule for themselves ({self_name})");
            return 1;
        }
        let msg = if tail_msg == "-" { read_stdin().trim().to_string() } else { tail_msg };
        if every.is_empty() || target.is_empty() || msg.is_empty() {
            eprintln!("usage: perch every <OnCalendar> <target> <message> [--label L]");
            return 1;
        }
        return run_brokered_schedule(
            &sock,
            vec!["create".into(), String::new(), every, label.unwrap_or_default(), msg],
        );
    }

    let now = perch_core::fs_util::now_ms();
    if let Some(brief) = spawn_brief {
        if every.is_empty() || target.is_empty() {
            eprintln!(
                "usage: perch every <OnCalendar> <name> --spawn <brief.md> [--node N] [--identity I] [--model M] [--thinking T] [--keep-runs N] [--gpu] [--quiet-hours HH:MM-HH:MM] [--no-catch-up] [--label L] [--id ID]"
            );
            return 1;
        }
        let desc = desc_flag.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
            if tail_msg.is_empty() { format!("Spawn routine {target}") } else { tail_msg }
        });
        let spec = perch_types::ScheduleSpawn {
            brief,
            node,
            identity,
            model,
            thinking,
            keep_runs,
            gpu,
            quiet_hours,
        };
        let res = (|| -> Result<String, String> {
            let mut entry = perch_core::schedule::add_spawn(
                paths,
                &every,
                &target,
                spec,
                &desc,
                label,
                !no_catch_up,
                &cli_actor(),
                now,
            )?;
            if let Some(cid) = custom_id {
                let cid = valid_custom_id(&cid)?;
                let _ = perch_core::schedule::remove_entry(paths, &entry.id, None);
                entry.id = cid;
                perch_core::schedule::upsert_entry(paths, entry.clone(), now)?;
            }
            let next = entry.next_fire.map(perch_core::schedule::fmt_local).unwrap_or_else(|| "?".into());
            Ok(format!("Scheduled spawn {} ({}) next at {next}.", entry.id, entry.target))
        })();
        return finish(res.map_err(|e| format!("perch every: {e}")));
    }

    let message = if tail_msg == "-" { read_stdin().trim().to_string() } else { tail_msg };
    if every.is_empty() || target.is_empty() || message.is_empty() {
        eprintln!("usage: perch every <OnCalendar> <target> <message> [--label L] [--id ID] [--no-catch-up] [--grace-sec N]");
        return 1;
    }
    let res = (|| -> Result<String, String> {
        let mut entry = perch_core::schedule::add_recurring(
            paths,
            &every,
            &target,
            &message,
            label,
            !no_catch_up,
            grace_sec,
            &cli_actor(),
            now,
        )?;
        if let Some(cid) = custom_id {
            let cid = valid_custom_id(&cid)?;
            let _ = perch_core::schedule::remove_entry(paths, &entry.id, None);
            entry.id = cid;
            perch_core::schedule::upsert_entry(paths, entry.clone(), now)?;
        }
        let next = entry.next_fire.map(perch_core::schedule::fmt_local).unwrap_or_else(|| "?".into());
        Ok(format!("Scheduled {} for {} next at {next}.", entry.id, entry.target))
    })();
    finish(res.map_err(|e| format!("perch every: {e}")))
}

fn schedule_cmd(paths: &Paths, rest: Vec<String>) -> i32 {
    let sub = rest.first().map(String::as_str).unwrap_or("list");
    let mut a: Vec<String> = rest.get(1..).unwrap_or_default().to_vec();

    if let Some(sock) = std::env::var_os("PERCH_JOB_SOCKET").filter(|v| !v.is_empty()) {
        return match sub {
            "list" | "ls" => run_brokered_schedule(&sock, vec!["list".into()]),
            "rm" | "cancel" | "del" | "delete" => {
                let id = a.first().cloned().unwrap_or_default();
                if id.is_empty() {
                    eprintln!("usage: perch schedule rm <id>");
                    return 1;
                }
                run_brokered_schedule(&sock, vec!["cancel".into(), id])
            }
            _ => {
                eprintln!("perch schedule: only list and rm/cancel are available inside a sandboxed worker");
                1
            }
        };
    }

    let now = perch_core::fs_util::now_ms();
    match sub {
        "list" | "ls" => {
            let all = take_bool_flag(&mut a, "--all");
            let as_json = take_bool_flag(&mut a, "--json");
            let entries = perch_core::schedule::list_entries(paths, all);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".into()));
            } else {
                println!("{}", perch_core::schedule::format_list(&entries, now));
            }
            0
        }
        "rm" | "cancel" | "del" | "delete" => {
            let id = a.first().cloned().unwrap_or_default();
            if id.is_empty() {
                eprintln!("usage: perch schedule rm <id>");
                return 1;
            }
            finish(
                perch_core::schedule::remove_entry(paths, &id, None)
                    .map(|e| format!("Removed schedule {} ({}).", e.id, e.target))
                    .map_err(|e| format!("perch schedule rm: {e}")),
            )
        }
        "run" => {
            let force = take_bool_flag(&mut a, "--force");
            let id = a.first().cloned().unwrap_or_default();
            if id.is_empty() {
                eprintln!("usage: perch schedule run <id> [--force]");
                return 1;
            }
            finish(
                perch_core::schedule::run_now(paths, &id, force, now)
                    .map(|ev| {
                        let st = if ev.result.skipped { "skipped" } else if ev.result.ok { "ok" } else { "failed" };
                        format!("{}: {st} — {}", ev.entry_id, ev.result.detail)
                    })
                    .map_err(|e| format!("perch schedule run: {e}")),
            )
        }
        "tick" => {
            let events = perch_core::schedule::tick(paths, now);
            if events.is_empty() {
                println!("(nothing due)");
            } else {
                for ev in events {
                    let st = if ev.result.skipped { "skipped" } else if ev.result.ok { "ok" } else { "failed" };
                    println!("{}: {st} — {}", ev.entry_id, ev.result.detail);
                }
            }
            0
        }
        "log" => {
            let limit = args::take_flag(&mut a, "--limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(30);
            let recs = perch_core::schedule::read_log(paths, limit);
            if recs.is_empty() {
                println!("(no schedule fires logged)");
            } else {
                for r in recs {
                    let when = perch_core::schedule::fmt_local(r.ts);
                    let st = if r.skipped { "skipped" } else if r.ok { "ok" } else { "failed" };
                    let late = r
                        .late_ms
                        .filter(|&ms| ms >= 60_000)
                        .map(|ms| format!(" (late {})", perch_core::schedule::fmt_duration(ms)))
                        .unwrap_or_default();
                    println!("[{when}] {} -> {} [{st}]{late}: {}", r.id, r.target, r.detail);
                }
            }
            0
        }
        "init-defaults" => finish(
            perch_core::schedule::ensure_boss_heartbeat(paths, now)
                .map(|added| {
                    if added {
                        format!(
                            "Installed default {} ({}).",
                            perch_core::schedule::BOSS_HEARTBEAT_ID,
                            perch_core::schedule::BOSS_HEARTBEAT_CALENDAR
                        )
                    } else {
                        format!("{} is already configured.", perch_core::schedule::BOSS_HEARTBEAT_ID)
                    }
                })
                .map_err(|e| format!("perch schedule init-defaults: {e}")),
        ),
        _ => {
            eprintln!("usage: perch schedule list [--all] [--json] | rm <id> | run <id> [--force] | tick | log [--limit N] | init-defaults");
            1
        }
    }
}

fn review(paths: &Paths, rest: &[String]) -> i32 {
    let sub = rest.first().map(String::as_str).unwrap_or("");
    let mut a: Vec<String> = rest.get(1..).unwrap_or_default().to_vec();
    if sub == "release" {
        let id = a.first().map(String::as_str).unwrap_or("");
        let ix = a.get(1).map(String::as_str).unwrap_or("");
        // TS: String(Number(ix)) !== ix, i.e. a canonical decimal integer.
        let n = args::canonical_int(ix);
        let valid = !id.is_empty()
            && perch_core::store::is_valid_review_id(id)
            && n.is_some_and(perch_core::reviews::valid_review_file)
            && a.len() == 2;
        if !valid {
            eprintln!("usage: perch review release <review-id> <file-index>");
            return 1;
        }
        let released = perch_core::review_feedback::release_review_feedback(paths, id, n.unwrap_or(0) as usize);
        if let Err(e) = &released {
            eprintln!("{e}");
        }
        return released.map_or(1, |()| 0);
    }
    if sub != "add" {
        eprintln!(
            "usage: perch review add [--from worker] <title> <request> <file> ... | perch review release <review-id> <file-index>"
        );
        return 1;
    }
    let explicit_from = if a.first().map(String::as_str) == Some("--from") {
        let v = a.get(1).cloned();
        a.drain(0..a.len().min(2));
        v
    } else {
        None
    };
    let title = a.first().cloned().unwrap_or_default();
    let request = a.get(1).cloned().unwrap_or_default();
    let files: Vec<&std::path::Path> = a.iter().skip(2).map(std::path::Path::new).collect();
    if let Some(sock) = std::env::var_os("PERCH_JOB_SOCKET").filter(|v| !v.is_empty()) {
        return match perch_core::jobd::request_review_add(
            std::path::Path::new(&sock),
            explicit_from.as_deref(),
            &title,
            &request,
            &files,
        ) {
            Ok(reply) => {
                print!("{}", reply.stdout);
                eprint!("{}", reply.stderr);
                reply.status
            }
            Err(e) => {
                eprintln!("perch review: {e}");
                1
            }
        };
    }
    let source = explicit_from
        .or_else(|| std::env::var("PERCH_NAME").ok())
        .unwrap_or_else(|| "local".into());
    let added = perch_core::reviews::add_review(paths, &title, &request, &source, &files);
    finish(
        added
            .map(|item| format!("Queued for Overview → Needs review ({} files).", item.files.len()))
            .map_err(|e| {
                let sandboxed = std::env::var("PERCH_IDENTITY")
                    .ok()
                    .is_some_and(|id| !id.is_empty() && id != "host");
                if sandboxed && e.contains("Read-only file system") {
                    format!("perch review: {e} (sandboxed review add requires jobBroker / PERCH_JOB_SOCKET)")
                } else {
                    format!("perch review: {e}")
                }
            }),
    )
}

fn telemetry(rest: &[String]) -> i32 {
    let usage =
        "usage: perch telemetry <host> [--from YYYY-MM-DD|ISO] [--to YYYY-MM-DD|ISO] [--csv]";
    let result = (|| -> Result<String, String> {
        let p = args::parse(rest, &["--from", "--to"], &["--csv"])?;
        let [host] = p.positional.as_slice() else {
            return Err("expected one device hostname or node name".into());
        };
        perch_core::telemetry::export_telemetry(
            &telemetry_dir(),
            host,
            p.value("--from"),
            p.value("--to"),
            p.flag("--csv"),
        )
    })();
    match result {
        Ok(out) => {
            let mut o = std::io::stdout().lock();
            // A closed pipe (e.g. `| head`) is not an error.
            let _ = o.write_all(out.as_bytes());
            0
        }
        Err(e) => {
            eprintln!("perch telemetry: {e}\n{usage}");
            1
        }
    }
}

fn spawn(paths: &Paths, rest: Vec<String>) -> i32 {
    // What the boss's spawn tool does, from a shell: perch spawn <name> <brief file|-> [--node N] [--model M] [--thinking T] [--identity I]
    let mut a = rest;
    let node = args::take_flag(&mut a, "--node");
    let model = args::take_flag(&mut a, "--model");
    let thinking = args::take_flag(&mut a, "--thinking");
    let identity = args::take_flag(&mut a, "--identity");
    let routine = if let Some(i) = a.iter().position(|s| s == "--routine") {
        a.remove(i);
        true
    } else {
        false
    };
    let mut write_paths = Vec::new();
    while let Some(i) = a.iter().position(|s| s == "--path" || s == "--repo") {
        let Some(value) = a.get(i + 1).filter(|s| !s.is_empty() && !s.starts_with('-')).cloned() else {
            eprintln!("perch spawn: --path/--repo needs a directory");
            return 2;
        };
        a.drain(i..i + 2);
        write_paths.push(value);
    }
    let (Some(name), Some(file)) = (
        a.first().filter(|s| !s.is_empty()),
        a.get(1).filter(|s| !s.is_empty()),
    ) else {
        eprintln!(
            "usage: perch spawn <name> <brief.md | -> [--node <node>] [--model provider/id] [--thinking level] [--identity <profile>] [--routine]"
        );
        return 1;
    };
    if a.len() != 2 {
        eprintln!("perch spawn: unexpected argument (repeat --repo DIR or --path DIR)");
        return 2;
    }
    let brief = if file == "-" { Ok(read_stdin()) } else { std::fs::read_to_string(file) };
    let brief = brief.map_err(|e| format!("{file}: {e}"));
    finish(brief.and_then(|brief| {
        let req = SpawnRequest {
            name: name.clone(),
            brief,
            model,
            thinking,
            node,
            identity,
            paths: write_paths,
            routine,
        };
        spawn_worker(paths, &req, None)
    }))
}

/// `perch identity-exec <profile> [--agent <name>] -- <cmd...>`.
fn identity_exec(paths: &Paths, rest: Vec<String>) -> i32 {
    let sep = rest.iter().position(|s| s == "--");
    let (head, cmd) = match sep {
        Some(i) => (rest[..i].to_vec(), rest[i + 1..].to_vec()),
        None => {
            eprintln!("usage: perch identity-exec <profile> [--agent <name>] -- <cmd...>");
            return 2;
        }
    };
    let mut a = head;
    let agent = args::take_flag(&mut a, "--agent");
    let Some(raw_id) = a.first() else {
        eprintln!("usage: perch identity-exec <profile> [--agent <name>] -- <cmd...>");
        return 2;
    };
    let id = match raw_id.parse::<perch_types::Identity>() {
        Ok(id) => id,
        Err(e) => {
            eprintln!("perch identity-exec: {e}");
            return 2;
        }
    };
    match perch_core::identity::exec_identity(paths, &id, agent.as_deref(), &cmd) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("perch identity-exec: {e}");
            1
        }
    }
}

/// `perch remote <op>`: the device side of a node, run over ssh by the boss's machine. JSON on stdout.
fn job_command(paths: &Paths, command: &str, args: Vec<String>) -> i32 {
    use perch_core::jobd;
    use std::path::Path;
    let result = match (command, args.as_slice()) {
        ("jobd-wrap", [id, name, sep, cmd @ ..]) if sep == "--" => {
            id.parse().and_then(|id| jobd::wrap(paths, id, name, cmd))
        }
        ("job-sandbox", [id, name, socket, argv @ ..]) => {
            id.parse().and_then(|id| jobd::exec_worker(paths, id, name, Path::new(socket), argv)).map(|_| 0)
        }
        ("job-payload", [plan, tmp]) => jobd::exec_payload(paths, Path::new(plan), Path::new(tmp)).map(|_| 0),
        ("job-client", _) => (|| {
            let sock = std::env::var_os("PERCH_JOB_SOCKET").ok_or("missing Perch job socket")?;
            let req = jobd::Request {
                args,
                cwd: std::env::current_dir().map_err(|e| e.to_string())?.to_string_lossy().into_owned(),
                env: std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect(),
            };
            let reply = jobd::request(Path::new(&sock), &req).map_err(|e| e.to_string())?;
            print!("{}", reply.stdout);
            eprint!("{}", reply.stderr);
            Ok(reply.status)
        })(),
        _ => Err("invalid job broker command".into()),
    };
    result.unwrap_or_else(|error| { eprintln!("perch {command}: {error}"); 2 })
}

fn remote(paths: &Paths, rest: &[String]) -> i32 {
    let op = rest.first().map(String::as_str).unwrap_or("");
    let args = rest.get(1..).unwrap_or_default();
    // Only sync and launch take a JSON request on stdin (TS reads fd 0 only for those).
    let input = if matches!(op, "sync" | "launch") { read_stdin() } else { String::new() };
    let hw = (op == "sync").then(|| {
        perch_hw::sample_hw(&perch_hw::SampleOpts {
            cpu_prev_file: Some(paths.node_dir().join("cpu.prev")),
            gpu: perch_hw::GpuOpt::Sample,
            ..Default::default()
        })
    });
    let (code, out) = perch_core::remote::run_remote_op(paths, op, args, &input, hw);
    println!("{out}");
    code
}

/// `perch corpus` (was `scripts/dictation-corpus.py`): inspect the local dictation corpus.
fn corpus(rest: &[String]) -> i32 {
    const USAGE: &str = "usage: perch corpus {list,play,export,manifest} ...\n  list                         take IDs and metadata without text\n  play <id>                    play a take locally (requires ffplay)\n  export <id> <name.wav>       copy a WAV under a new name inside the private directory\n  manifest <name.jsonl> [--candidates]  write private JSONL inside the data directory";
    let root = dictation_dir();
    let sub = rest.first().map(String::as_str).unwrap_or("");
    let a: Vec<&str> = rest.iter().skip(1).map(String::as_str).collect();
    let usage_err = || {
        eprintln!("{USAGE}");
        2
    };
    let fail = |e: String| {
        eprintln!("{e}");
        1
    };
    match (sub, a.as_slice()) {
        ("list", []) => match perch_stt::list_corpus(&root) {
            Ok(lines) => {
                for l in lines {
                    println!("{l}");
                }
                0
            }
            Err(e) => fail(e.to_string()),
        },
        ("play", [id]) => perch_stt::play_take(&root, id).map_or_else(fail, |_| 0),
        ("export", [id, name]) => finish(perch_stt::export_take(&root, id, name).map(|p| p.display().to_string())),
        ("manifest", rest) => {
            let candidates = rest.contains(&"--candidates");
            let names: Vec<&&str> = rest.iter().filter(|x| **x != "--candidates").collect();
            let [name] = names.as_slice() else {
                return usage_err();
            };
            finish(perch_stt::write_manifest(&root, name, candidates).map(|(n, p)| format!("{n} rows: {}", p.display())))
        }
        ("-h" | "--help", _) => {
            println!("{USAGE}");
            0
        }
        _ => usage_err(),
    }
}

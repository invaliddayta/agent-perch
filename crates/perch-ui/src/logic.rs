//! Pure dashboard logic from `store.ts`, `ui.tsx` (routes) and `chat.tsx` (unread), plus the
//! and live background-work labels (`Status.background`).

use crate::types::{ChatLine, Snapshot, Status};

/// What a worker shows as: its state, "needs" (a question for the user) or "waiting" (idle
/// but with live background work: subagents or jobs; never shown as plain idle).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Needs,
    Dead,
    Error,
    Asking,
    Working,
    Waiting,
    Idle,
    Done,
    Offline,
    Stopped,
}

pub const ORDER: [Shown; 10] = [
    Shown::Needs,
    Shown::Dead,
    Shown::Error,
    Shown::Asking,
    Shown::Working,
    Shown::Waiting,
    Shown::Idle,
    Shown::Done,
    Shown::Offline,
    Shown::Stopped,
];

impl Shown {
    pub fn from_state(s: &str) -> Shown {
        match s {
            "working" => Shown::Working,
            "asking" => Shown::Asking,
            "needs" => Shown::Needs,
            "done" => Shown::Done,
            "error" => Shown::Error,
            "dead" => Shown::Dead,
            "offline" => Shown::Offline,
            "stopped" => Shown::Stopped,
            "waiting" => Shown::Waiting,
            _ => Shown::Idle,
        }
    }
    /// The CSS name (`--s-<key>`, `st-<key>`).
    pub fn key(self) -> &'static str {
        match self {
            Shown::Needs => "needs",
            Shown::Dead => "dead",
            Shown::Error => "error",
            Shown::Asking => "asking",
            Shown::Working => "working",
            Shown::Waiting => "waiting",
            Shown::Idle => "idle",
            Shown::Done => "done",
            Shown::Offline => "offline",
            Shown::Stopped => "stopped",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Shown::Working => "working",
            Shown::Asking => "asking boss",
            Shown::Needs => "needs you",
            Shown::Idle => "idle",
            Shown::Waiting => "waiting",
            Shown::Done => "done",
            Shown::Error => "error",
            Shown::Dead => "dead",
            Shown::Offline => "offline",
            Shown::Stopped => "stopped",
        }
    }
    fn rank(self) -> usize {
        ORDER.iter().position(|x| *x == self).unwrap_or(ORDER.len())
    }
}

/// `var(--s-<state>)`; unknown states use the idle colour.
pub fn color(s: &str) -> String {
    let known = [
        "working", "asking", "needs", "idle", "waiting", "done", "error", "dead", "offline",
        "stopped",
    ];
    format!("var(--s-{})", if known.contains(&s) { s } else { "idle" })
}

pub fn shown(s: &Snapshot, w: &Status) -> Shown {
    if s.questions
        .iter()
        .any(|q| q.worker.as_deref() == Some(w.name.as_str()))
    {
        return Shown::Needs;
    }
    let st = Shown::from_state(&w.state);
    let background = w.background.as_ref();
    if st == Shown::Idle && background.is_some_and(|b| b.subagents + b.jobs + b.queued_jobs > 0) {
        Shown::Waiting
    } else {
        st
    }
}

fn plural(n: u32, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// How long a job has run or waited: "40s", "12m", "1h07m", "2d03h".
pub fn job_age(since: f64, now: f64) -> String {
    let s = ((now - since) / 1000.0).max(0.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{:02}h", s / 86400, s % 86400 / 3600),
    }
}

/// One job: "mk2-route · 1h07m", "train · queued (GPU) · 5m".
pub fn job_text(j: &perch_types::JobRef, now: f64) -> String {
    let age = job_age(j.since as f64, now);
    match (j.queued, j.gpu) {
        (false, _) => format!("{} · {age}", j.name),
        (true, false) => format!("{} · queued · {age}", j.name),
        (true, true) => format!("{} · queued (GPU) · {age}", j.name),
    }
}

/// The short form for chips: "job mk2-route · 1h07m", "2 subagents, 3 jobs (mk2-route 1h07m +2)",
/// "job train · queued (GPU) · 5m"; "" without background work. Without a job list (an older
/// server) only counts: "1 job, 2 queued jobs".
pub fn background_text(s: &Snapshot, w: &Status) -> String {
    let Some(b) = &w.background else {
        return String::new();
    };
    let mut parts = Vec::new();
    if b.subagents > 0 {
        parts.push(plural(b.subagents, "subagent"));
    }
    let total = b.jobs + b.queued_jobs;
    let first = b.job_list.iter().find(|j| !j.queued).or(b.job_list.first());
    match first {
        _ if total == 0 => {}
        Some(j) if total == 1 => parts.push(format!("job {}", job_text(j, s.now))),
        Some(j) => parts.push(format!("{total} jobs ({} {} +{})", j.name, job_age(j.since as f64, s.now), total - 1)),
        None => {
            if b.jobs > 0 {
                parts.push(plural(b.jobs, "job"));
            }
            if b.queued_jobs > 0 {
                parts.push(plural(b.queued_jobs, "queued job"));
            }
        }
    }
    parts.join(", ")
}

/// Every piece of background work for the worker sheet: "2 subagents", "job mk2-route · 1h07m",
/// "job train · queued (GPU) · 5m" (counts for jobs beyond the list).
pub fn background_lines(s: &Snapshot, w: &Status) -> Vec<String> {
    let Some(b) = &w.background else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if b.subagents > 0 {
        out.push(plural(b.subagents, "subagent"));
    }
    out.extend(b.job_list.iter().map(|j| format!("job {}", job_text(j, s.now))));
    let more = (b.jobs + b.queued_jobs).saturating_sub(b.job_list.len() as u32);
    if more > 0 {
        out.push(format!("+{}", plural(more, if b.job_list.is_empty() { "job" } else { "more job" })));
    }
    out
}

/// The chip text: "working · 2 subagents", "waiting · 1 job", "needs you", "idle".
pub fn status_label(s: &Snapshot, w: &Status) -> String {
    let st = shown(s, w);
    let bg = background_text(s, w);
    if bg.is_empty() || !matches!(st, Shown::Working | Shown::Waiting | Shown::Asking) {
        st.label().to_string()
    } else {
        format!("{} · {bg}", st.label())
    }
}

pub fn sorted_workers(s: &Snapshot) -> Vec<&Status> {
    let mut v: Vec<&Status> = s.workers.iter().collect();
    // Stable, like Array.prototype.sort.
    v.sort_by(|a, b| {
        shown(s, a).rank().cmp(&shown(s, b).rank()).then(
            b.updated
                .partial_cmp(&a.updated)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    v
}

/// How many workers live on a device right now: `node` names a remote device, no node means
/// this machine. Ended and archived workers don't count (a node's own agent list keeps every
/// worker it ever had).
pub fn live_workers(s: &Snapshot, device: &str, local: bool) -> usize {
    s.workers
        .iter()
        .filter(|w| w.state != "stopped" && w.archived != Some(true))
        .filter(|w| match &w.node {
            Some(n) => n == device,
            None => local,
        })
        .count()
}

pub fn boss_running(s: &Snapshot) -> bool {
    s.boss_tmux
        && s.boss
            .as_ref()
            .is_some_and(|b| b.state != "stopped" && b.state != "dead")
}

/// The state shown for a terminal session.
pub fn session_state(s: &Snapshot, name: &str) -> String {
    if name == "boss" {
        return s
            .boss
            .as_ref()
            .map(|b| b.state.clone())
            .unwrap_or_else(|| "idle".into());
    }
    match s
        .workers
        .iter()
        .find(|w| w.tmux.as_deref() == Some(name) && w.state != "stopped")
    {
        Some(w) => shown(s, w).key().to_string(),
        None => "stopped".into(),
    }
}

pub fn term_exists(s: &Snapshot, n: &str) -> bool {
    if n == "boss" {
        return s.boss_tmux;
    }
    s.workers.iter().any(|w| w.tmux.as_deref() == Some(n))
        || s.unmanaged.iter().any(|t| t.name == n)
}

// ---------------------------------------------------------------- routes

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Overview,
    Boss,
    Term(Option<String>),
    Settings,
    Approvals,
    Scheduled,
}

impl Route {
    pub fn view(&self) -> &'static str {
        match self {
            Route::Overview => "overview",
            Route::Boss => "boss",
            Route::Term(_) => "term",
            Route::Settings => "settings",
            Route::Approvals => "approvals",
            Route::Scheduled => "scheduled",
        }
    }
    pub fn term_name(&self) -> Option<&str> {
        match self {
            Route::Term(n) => n.as_deref(),
            _ => None,
        }
    }
}

/// `#/boss`, `#/t/<name>` …; anything else opens the device's home view (`np-home`, default boss).
pub fn parse_route(hash: &str, home: Option<&str>) -> Route {
    let h = hash.strip_prefix('#').unwrap_or(hash);
    let h = h.strip_prefix('/').unwrap_or(h);
    match h {
        "boss" => Route::Boss,
        "settings" => Route::Settings,
        "approvals" => Route::Approvals,
        "scheduled" => Route::Scheduled,
        "t" | "t/" => Route::Term(None),
        "overview" => Route::Overview,
        _ if h.starts_with("t/") => Route::Term(Some(decode_uri_component(&h[2..]))),
        _ => {
            if home == Some("overview") {
                Route::Overview
            } else {
                Route::Boss
            }
        }
    }
}

pub fn term_href(name: &str) -> String {
    format!("#/t/{}", encode_uri_component(name))
}

/// `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `decodeURIComponent`, lenient: a malformed escape stays as it is.
pub fn decode_uri_component(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

// ---------------------------------------------------------------- unread boss lines

#[derive(Debug, Default, Clone)]
pub struct Unread {
    pub seen: f64,
    pub last_boss: f64,
    pub unread: usize,
}

impl Unread {
    /// Returns true when `seen` moved (persist it).
    pub fn mark_seen(&mut self) -> bool {
        self.unread = 0;
        if self.last_boss > self.seen {
            self.seen = self.last_boss;
            return true;
        }
        false
    }
    /// Recount; `visible`: the chat is on screen and the document is visible.
    pub fn count(&mut self, lines: &[ChatLine], visible: bool) -> bool {
        let boss: Vec<&ChatLine> = lines.iter().filter(|l| l.from == "boss").collect();
        self.last_boss = boss.last().map(|l| l.ts).unwrap_or(0.0);
        let moved = if visible { self.mark_seen() } else { false };
        self.unread = boss.iter().filter(|l| l.ts > self.seen).count();
        moved
    }
}

/// The first word of an activity note ("ended", "told", ...), if it can join a group: no attachments.
fn act_verb(l: &ChatLine) -> Option<&str> {
    let plain = l.images.as_ref().is_none_or(|v| v.is_empty()) && l.files.as_ref().is_none_or(|v| v.is_empty());
    (l.from == "act" && plain).then(|| l.text.split(' ').next()).flatten().filter(|v| !v.is_empty())
}

/// End of the run of activity notes starting at `i` that share their verb and follow each other
/// within 5 minutes (one boss turn, e.g. 60 `end` calls), or `i` if line `i` can't start one.
pub fn act_run(chat: &[ChatLine], i: usize) -> usize {
    let Some(verb) = act_verb(&chat[i]) else { return i };
    let mut j = i + 1;
    while j < chat.len() && act_verb(&chat[j]) == Some(verb) && chat[j].ts - chat[j - 1].ts <= 5.0 * 60_000.0 {
        j += 1;
    }
    j
}

/// The collapsed line of such a run: "ended 60 workers", "told ×3 (1 worker)".
pub fn act_label(run: &[ChatLine]) -> String {
    let verb = run.first().map(|l| l.text.split(' ').next().unwrap_or("")).unwrap_or("");
    let mut names: Vec<&str> = run.iter().filter_map(|l| l.worker.as_deref()).collect();
    names.sort_unstable();
    names.dedup();
    let n = run.len();
    let w = |k: usize| if k == 1 { "worker" } else { "workers" };
    if names.len() == n {
        format!("{verb} {n} {}", w(n))
    } else if names.is_empty() {
        format!("{verb} ×{n}")
    } else {
        format!("{verb} ×{n} ({} {})", names.len(), w(names.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Question;
    use perch_types::Background;

    fn w(name: &str, state: &str, updated: f64) -> Status {
        Status {
            name: name.into(),
            state: state.into(),
            updated,
            ..Default::default()
        }
    }

    #[test]
    fn shown_and_order() {
        let mut s = Snapshot {
            workers: vec![
                w("a", "idle", 1.0),
                w("b", "working", 2.0),
                w("c", "dead", 3.0),
                w("d", "working", 5.0),
            ],
            ..Default::default()
        };
        s.questions.push(Question {
            id: "q".into(),
            worker: Some("a".into()),
            ..Default::default()
        });
        let names: Vec<&str> = sorted_workers(&s).iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["a", "c", "d", "b"]);
        assert_eq!(shown(&s, &s.workers[0]), Shown::Needs);
        assert_eq!(color("weird"), "var(--s-idle)");
    }

    #[test]
    fn live_workers_per_device_skip_ended_and_archived() {
        let on = |name: &str, state: &str, node: Option<&str>| Status {
            node: node.map(String::from),
            ..w(name, state, 1.0)
        };
        let mut gone = on("old", "idle", Some("laptop"));
        gone.archived = Some(true);
        let s = Snapshot {
            workers: vec![
                on("a", "working", None),
                on("b", "stopped", None),
                on("c", "offline", Some("laptop")),
                on("d", "idle", Some("laptop")),
                on("e", "stopped", Some("laptop")),
                gone,
            ],
            ..Default::default()
        };
        assert_eq!(live_workers(&s, "workstation", true), 1);
        assert_eq!(live_workers(&s, "laptop", false), 2);
        assert_eq!(live_workers(&s, "bench", false), 0);
    }

    #[test]
    fn background_is_never_plain_idle() {
        let s = Snapshot::default();
        let mut idle = w("a", "idle", 0.0);
        assert_eq!(status_label(&s, &idle), "idle");
        idle.background = Some(Background {
            subagents: 4,
            jobs: 0,
            queued_jobs: 0,
            ..Default::default()
        });
        assert_eq!(shown(&s, &idle), Shown::Waiting);
        assert_eq!(status_label(&s, &idle), "waiting · 4 subagents");
        idle.background = Some(Background {
            subagents: 0,
            jobs: 1,
            queued_jobs: 0,
            ..Default::default()
        });
        assert_eq!(status_label(&s, &idle), "waiting · 1 job");
        let mut busy = w("b", "working", 0.0);
        busy.background = Some(Background {
            subagents: 1,
            jobs: 2,
            queued_jobs: 1,
            ..Default::default()
        });
        assert_eq!(
            status_label(&s, &busy),
            "working · 1 subagent, 2 jobs, 1 queued job"
        );
        idle.background = Some(Background::default());
        assert_eq!(status_label(&s, &idle), "idle");
        let mut done = w("c", "done", 0.0);
        done.background = Some(Background {
            subagents: 1,
            jobs: 0,
            queued_jobs: 0,
            ..Default::default()
        });
        assert_eq!(status_label(&s, &done), "done");
    }

    #[test]
    fn waiting_on_jobs_names_them() {
        use perch_types::JobRef;
        let now = 10_000_000.0;
        let s = Snapshot { now, ..Default::default() };
        let job = |name: &str, queued, gpu, ago_s: u64| JobRef { name: name.into(), queued, gpu, since: now as u64 - ago_s * 1000 };
        let mut a = w("a", "idle", 0.0);
        a.background = Some(Background { jobs: 1, job_list: vec![job("mk2-route", false, false, 67 * 60 + 5)], ..Default::default() });
        assert_eq!(status_label(&s, &a), "waiting · job mk2-route · 1h07m");
        a.background = Some(Background { queued_jobs: 1, job_list: vec![job("train", true, true, 300)], ..Default::default() });
        assert_eq!(shown(&s, &a), Shown::Waiting);
        assert_eq!(status_label(&s, &a), "waiting · job train · queued (GPU) · 5m");
        a.background = Some(Background {
            subagents: 2,
            jobs: 2,
            queued_jobs: 1,
            job_list: vec![job("q", true, true, 900), job("route", false, false, 600), job("drc", false, false, 30)],
        });
        assert_eq!(status_label(&s, &a), "waiting · 2 subagents, 3 jobs (route 10m +2)");
        assert_eq!(
            background_lines(&s, &a),
            ["2 subagents", "job q · queued (GPU) · 15m", "job route · 10m", "job drc · 30s"]
        );
        assert_eq!(job_age(0.0, 2.0 * 86_400_000.0 + 3_600_000.0), "2d01h");
    }

    #[test]
    fn routes() {
        assert_eq!(parse_route("#/boss", None), Route::Boss);
        assert_eq!(parse_route("#/t", None), Route::Term(None));
        assert_eq!(
            parse_route("#/t/a%20b", None),
            Route::Term(Some("a b".into()))
        );
        assert_eq!(
            parse_route("#/t/%E0%A4%A", None),
            Route::Term(Some("%E0%A4%A".into()))
        );
        assert_eq!(parse_route("", Some("overview")), Route::Overview);
        assert_eq!(parse_route("#/nope", None), Route::Boss);
        assert_eq!(parse_route("#approvals", None), Route::Approvals);
        assert_eq!(term_href("a b/ü"), "#/t/a%20b%2F%C3%BC");
    }

    #[test]
    fn unread() {
        let l = |from: &str, ts: f64| ChatLine {
            from: from.into(),
            ts,
            ..Default::default()
        };
        let lines = vec![l("boss", 1.0), l("user", 2.0), l("boss", 3.0)];
        let mut u = Unread {
            seen: 1.0,
            ..Default::default()
        };
        assert!(!u.count(&lines, false));
        assert_eq!(u.unread, 1);
        assert!(u.count(&lines, true));
        assert_eq!((u.unread, u.seen), (0, 3.0));
    }

    #[test]
    fn act_runs_collapse_same_verb_within_a_turn() {
        let act = |ts: f64, text: &str, w: Option<&str>| ChatLine {
            ts,
            from: "act".into(),
            text: text.into(),
            worker: w.map(String::from),
            ..Default::default()
        };
        let mut chat: Vec<ChatLine> = (0..60).map(|i| act(1000.0 + i as f64, &format!("ended w{i}"), Some(&format!("w{i}")))).collect();
        chat.push(act(2000.0, "resumed w1", Some("w1")));
        chat.push(ChatLine { ts: 3000.0, from: "boss".into(), text: "done".into(), ..Default::default() });
        chat.push(act(4000.0, "told a: x", Some("a")));
        chat.push(act(4001.0, "told a: y", Some("a")));
        chat.push(act(4002.0 + 6.0 * 60_000.0, "told a: z", Some("a")));
        assert_eq!(act_run(&chat, 0), 60);
        assert_eq!(act_label(&chat[0..60]), "ended 60 workers");
        assert_eq!(act_run(&chat, 60), 61, "a different verb is its own line");
        assert_eq!(act_run(&chat, 61), 61, "boss lines never group");
        assert_eq!(act_run(&chat, 62), 64, "a gap over 5 min ends the run");
        assert_eq!(act_label(&chat[62..64]), "told ×2 (1 worker)");
        let mut img = act(5000.0, "told b: look", Some("b"));
        img.images = Some(vec!["x.png".into()]);
        assert_eq!(act_run(&[img], 0), 0, "lines with attachments stay single");
    }

}

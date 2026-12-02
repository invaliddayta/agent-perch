//! `state()` of server.ts: the dashboard snapshot behind `/api/state` and `/api/events`, its
//! change fingerprint, the 12 h timelines, workers' main folders and the model list.

use crate::app::App;
use perch_core::fs_util::{mtime_ms, now_ms, read_json, read_jsonl, read_text};
use perch_core::store::{is_valid_file_name, is_valid_media_name, 
    is_archived, list_agents, live_status, mailbox, message_files, node_live, open_questions, presences,
    read_status,
};
use perch_types::*;
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

pub const WINDOW: u64 = 12 * 3_600_000;

/// All agents with a status (`managedAgents()`).
pub fn managed_agents(app: &App) -> Vec<Status> {
    list_agents(&app.paths).iter().filter_map(|n| live_status(&app.paths, n)).collect()
}

/// `spendOwners()`.
pub fn spend_owners(app: &App, agents: &[Status], scanning: bool) -> Vec<SpendOwner> {
    let now = now_ms();
    let mut offline: BTreeMap<String, bool> = BTreeMap::new();
    agents
        .iter()
        .map(|a| match &a.node {
            None => SpendOwner { name: a.name.clone(), session_file: a.session_file.clone(), node: None, offline: None, source_path: None },
            Some(node) => {
                let off = *offline.entry(node.clone()).or_insert_with(|| {
                    node_live(&app.paths, node).is_none_or(|l| l.state != NodeState::On || now.saturating_sub(l.at) > 30_000)
                });
                SpendOwner {
                    name: a.name.clone(),
                    session_file: a.session_file.clone(),
                    node: Some(node.clone()),
                    offline: Some(off),
                    source_path: if scanning { read_status(&app.paths, &a.name).and_then(|s| s.session_file) } else { None },
                }
            }
        })
        .collect()
}

#[derive(serde::Deserialize)]
struct Ev {
    ts: u64,
    state: String,
}

/// `timeline()`: merged [start, end, state] segments of the last 12 h.
pub fn timeline(app: &App, name: &str, now: u64) -> Vec<(u64, u64, String)> {
    let events: Vec<Ev> = read_jsonl(&app.paths.events(name), Some(2000));
    let from = now.saturating_sub(WINDOW);
    let mut segs: Vec<(u64, u64, String)> = Vec::new();
    for (i, e) in events.iter().enumerate() {
        let start = e.ts.max(from);
        let end = events.get(i + 1).map_or(now, |n| n.ts).min(now);
        if end <= from || end <= start {
            continue;
        }
        if let Some(last) = segs.last_mut()
            && last.2 == e.state
            && last.1 == start
        {
            last.1 = end;
            continue;
        }
        segs.push((start, end, e.state.clone()));
    }
    // A dead agent's last state ends when its heartbeat stopped.
    if let Some(s) = live_status(&app.paths, name)
        && matches!(s.state, State::Stopped | State::Dead)
        && let Some(last) = segs.last_mut()
        && last.2 != s.state.as_str()
        && s.heartbeat < last.1
    {
        last.1 = last.0.max(s.heartbeat);
        let at = last.1;
        segs.push((at, now, s.state.as_str().to_string()));
    }
    segs
}

/// `whereOf()`: what the worker reported, else the first ~/workflows, ~/projects or ~/business
/// path in its brief (a file: its folder). Cached per brief mtime.
pub fn where_of(app: &App, w: &Status) -> Option<String> {
    if w.where_dir.is_some() {
        return w.where_dir.clone();
    }
    let path = app.paths.brief(&w.name);
    let m = mtime_ms(&path);
    if let Some((mt, wh)) = app.brief_where.lock().unwrap().get(&w.name)
        && *mt == m
    {
        return wh.clone();
    }
    let where_ = brief_where(&read_text(&path).unwrap_or_default());
    app.brief_where.lock().unwrap().insert(w.name.clone(), (m, where_.clone()));
    where_
}

pub fn brief_where(brief: &str) -> Option<String> {
    let re = perch_core::re!(r#"(?:~|/home/[^/\s]+)/(?:workflows|projects|business)/[^\s`'"()<>,;]+"#);
    let hit = re.find(brief)?;
    let mut w = hit.as_str().trim_end_matches(['.', ':']).to_string();
    if w.ends_with('/') {
        w.pop();
    }
    let last = w.rsplit('/').next().unwrap_or("");
    if perch_core::re!(r"(?i)\.[a-z0-9]{1,5}$").is_match(last)
        && let Some(i) = w.rfind('/')
    {
        w.truncate(i);
    }
    Some(w)
}

/// `models()`: the boss's models.json, else `pi --list-models` (cached 10 min).
pub fn models(app: &App) -> Vec<AvailableModel> {
    if let Some(m) = read_json::<ModelsFile>(&app.paths.models())
        && !m.models.is_empty()
    {
        return m.models;
    }
    cached_models(&app.model_cache, || {
        crate::nodes::run_cmd("pi", &["--list-models".to_string()], None, std::time::Duration::from_secs(20)).out
    })
}

/// The `pi --list-models` fallback cache.
#[derive(Default)]
pub struct ModelCache {
    at: Option<u64>,
    models: Vec<AvailableModel>,
    refreshing: bool,
}

/// One refresh at a time and never under the lock: while `list` runs (normally ~3 s, at most the
/// 20 s timeout), every other caller gets the previous list (empty before the first) at once
/// instead of queueing behind it (security pass N2: `GET /api/settings` needs no login).
pub fn cached_models(cache: &Mutex<ModelCache>, list: impl FnOnce() -> String) -> Vec<AvailableModel> {
    {
        let mut c = cache.lock().unwrap();
        if c.refreshing || c.at.is_some_and(|at| now_ms().saturating_sub(at) <= 600_000) {
            return c.models.clone();
        }
        c.refreshing = true;
    }
    struct Done<'a>(&'a Mutex<ModelCache>);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            // Also on a panic in `list`, so the flag cannot stick (poison-tolerant).
            self.0.lock().unwrap_or_else(|e| e.into_inner()).refreshing = false;
        }
    }
    let done = Done(cache);
    let models = parse_list_models(&list());
    let mut c = cache.lock().unwrap();
    (c.at, c.models) = (Some(now_ms()), models.clone());
    drop(c);
    drop(done);
    models
}

/// `pi --list-models` table -> models. Only rows under the `provider model ...` header with a
/// yes/no thinking column count: pi's "No models available ..." note (and its doc paths) are not
/// models. TS took every line after the first, so that note showed up as providers.
pub fn parse_list_models(out: &str) -> Vec<AvailableModel> {
    let mut lines = out.lines();
    if !lines.next().is_some_and(|h| h.split_whitespace().take(2).eq(["provider", "model"])) {
        return Vec::new();
    }
    lines
        .filter_map(|row| {
            let cols: Vec<&str> = row.split_whitespace().collect();
            let (&[provider, id, _, _, thinking], _) = cols.split_first_chunk::<5>()?;
            if thinking != "yes" && thinking != "no" {
                return None;
            }
            let yes = thinking == "yes";
            Some(AvailableModel {
                id: format!("{provider}/{id}"),
                provider: provider.into(),
                name: id.into(),
                reasoning: yes,
                thinking: if yes { perch_core::store::LEVELS.iter().map(|s| s.to_string()).collect() } else { vec!["off".into()] },
                context_window: None,
            })
        })
        .collect()
}

fn clip_chars(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// The full snapshot.
pub fn state(app: &App) -> Snapshot {
    let now = now_ms();
    let paths = &app.paths;
    let mut agents = managed_agents(app);
    let tmux_now = perch_core::tmux::sessions();
    let names: HashSet<&str> = tmux_now.iter().map(|t| t.name.as_str()).collect();
    // A dead agent's tmux session may be gone too: then there is no terminal to open. An agent on
    // a node that is offline has none to open either.
    for a in agents.iter_mut() {
        if a.state == State::Offline {
            a.tmux = None;
        }
        if a.state != State::Dead {
            continue;
        }
        let Some(t) = a.tmux.clone() else { continue };
        let gone = match &a.node {
            Some(node) => {
                let sess = t.get(node.len() + 1..).unwrap_or("");
                !node_live(paths, node).and_then(|l| l.sessions).unwrap_or_default().iter().any(|s| s == sess)
            }
            None => !names.contains(t.as_str()),
        };
        if gone {
            a.tmux = None;
        }
    }
    let questions = open_questions(paths);
    let arch: HashSet<String> =
        agents.iter().filter(|a| a.name != BOSS && is_archived(a, &questions, now)).map(|a| a.name.clone()).collect();
    let managed: HashSet<String> = agents.iter().filter_map(|a| a.tmux.clone()).collect();
    let present = presences(paths);
    let mut procs: Option<perch_core::adopt::Procs> = None;
    let pending = app.pending_adopts.lock().unwrap().clone();
    let unmanaged: Vec<UnmanagedSession> = tmux_now
        .iter()
        .filter(|t| !managed.contains(&t.name) && t.name != BOSS)
        .map(|t| {
            // A pi started by a script shows as its shell.
            let pi_shell = matches!(t.command.as_str(), "bash" | "zsh" | "sh" | "fish")
                && perch_core::adopt::pi_under(t.pid, procs.get_or_insert_with(perch_core::adopt::read_procs)).is_some();
            UnmanagedSession {
                name: t.name.clone(),
                command: if pi_shell { "pi".into() } else { t.command.clone() },
                path: t.path.clone(),
                pid: t.pid,
                created: t.created,
                activity: t.activity,
                adoptable: present.iter().filter(|x| x.tmux.as_deref() == Some(t.name.as_str())).cloned().collect(),
                pending: pending
                    .get(&t.name)
                    .map(|p| PendingAdoptView { name: p.name.clone(), since: p.since, error: p.error.clone() }),
            }
        })
        .collect();
    let bg = crate::background::scan(app, &agents);
    let roster = spend_owners(app, &agents, false);
    let spend = app.spend.snapshot(&roster);
    let split = app.spend.owners(&roster);
    let sub = |n: &str| split.get(n).map(|o| o.subagents).filter(|&u| u > 0.0);
    let boss = agents.iter().find(|a| a.name == BOSS).cloned().map(|mut b| {
        b.background = bg.get(&b.name).cloned();
        b.subagent_cost = sub(&b.name);
        b
    });
    let workers: Vec<Status> = agents
        .iter()
        .filter(|a| a.name != BOSS)
        .map(|a| {
            let mut w = a.clone();
            w.where_dir = where_of(app, a);
            w.archived = arch.contains(&a.name).then_some(true);
            w.mail = Some(mailbox(paths, &a.name).into_iter().map(|mut m| {
                m.text = clip_chars(&m.text, 160);
                m
            }).collect());
            w.background = bg.get(&a.name).cloned();
            w.subagent_cost = sub(&a.name);
            w
        })
        .collect();
    let timeline = workers
        .iter()
        .filter(|w| !arch.contains(&w.name))
        .map(|w| (w.name.clone(), timeline(app, &w.name, now)))
        .collect();
    Snapshot {
        now,
        home: paths.root.to_string_lossy().into_owned(),
        host: perch_core::dead::hostname(),
        user: perch_core::store::user_name(&perch_core::store::load_settings(paths)),
        version: app.cfg.version.clone(),
        boss_tmux: names.contains(BOSS),
        boss,
        spend,
        workers,
        recoveries: perch_core::recovery::recoveries(paths).iter().map(|r| r.to_info()).collect(),
        devices: app.devices.state(app),
        apps: app.notifier.apps_state(),
        resources: app.resources.state(),
        questions,
        reviews: perch_core::reviews::pending_reviews(paths),
        schedules: perch_core::schedule::list_for_dashboard(paths, now),
        chat: chat_view(paths, read_jsonl(&paths.chat(), Some(300))),
        unmanaged,
        timeline,
        window: WINDOW,
        usage: app.usage.usage(),
        upload_max: app.cfg.upload_max,
        approvals: app.approvals.pending_summaries(),
        leases: app.approvals.active_leases(),
        secure_url: app.secure_url(),
    }
}

/// Marks attachments whose upload is gone and not in the upload archive, so the UI can say
/// "expired" (archived ones come back on first use).
pub fn chat_view(paths: &perch_core::Paths, lines: Vec<perch_types::ChatLine>) -> Vec<perch_types::ChatView> {
    lines
        .into_iter()
        .map(|line| {
            let gone = |kind: &str, n: &str| !perch_core::uploads::is_archived(paths, &format!("{kind}/{n}"));
            let imgs = line.images.iter().flatten().filter(|n| is_valid_media_name(n) && !paths.media(n).exists() && gone("media", n));
            let files = line.files.iter().flatten().map(|f| &f.name).filter(|n| is_valid_file_name(n) && !paths.file(n).exists() && gone("files", n));
            let expired = imgs.chain(files).cloned().collect();
            perch_types::ChatView { line, expired }
        })
        .collect()
}

/// `fingerprint()`: a cheap mtime list of everything the page shows.
pub fn fingerprint(app: &App) -> Vec<u64> {
    let p = &app.paths;
    let mut parts = vec![mtime_ms(&p.chat()), mtime_ms(&p.media_dir()), mtime_ms(&p.files_dir()), mtime_ms(&p.questions()), mtime_ms(&p.settings()), mtime_ms(&p.recoveries()), mtime_ms(&p.reviews()), mtime_ms(&p.schedule()), mtime_ms(&p.health_dir())];
    for n in list_agents(p) {
        parts.extend([mtime_ms(&p.status(&n)), mtime_ms(&p.inbox(&n)), mtime_ms(&p.picked(&n))]);
    }
    parts.push(mtime_ms(&p.present()));
    for f in message_files(&p.questions()) {
        parts.push(mtime_ms(&p.questions().join(f)));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_where_finds_the_folder() {
        assert_eq!(brief_where("Work in ~/workflows/x/y. Then"), Some("~/workflows/x/y".into()));
        assert_eq!(brief_where("see /home/p/projects/app/src/main.rs, ok"), Some("/home/p/projects/app/src".into()));
        assert_eq!(brief_where("dir ~/business/acme/:"), Some("~/business/acme".into()));
        assert_eq!(brief_where("nothing here"), None);
    }

    #[test]
    fn clip_counts_chars() {
        assert_eq!(clip_chars("äöü", 2), "äö");
        assert_eq!(clip_chars("ab", 5), "ab");
    }

    #[test]
    fn chat_view_marks_swept_uploads_expired() {
        let tmp = tempfile::tempdir().unwrap();
        let p = perch_core::Paths::new(tmp.path());
        std::fs::create_dir_all(p.media_dir()).unwrap();
        std::fs::create_dir_all(p.files_dir()).unwrap();
        std::fs::write(p.media("ikept0000001.png"), b"x").unwrap();
        std::fs::write(p.file("fkept0000001-a.txt"), b"x").unwrap();
        let line = ChatLine {
            ts: 1,
            from: "user".into(),
            images: Some(vec!["ikept0000001.png".into(), "igone0000001.png".into()]),
            files: Some(["fkept0000001-a.txt", "fgone0000001-b.txt"].map(|n| ChatFile { name: n.into(), size: 1 }).to_vec()),
            ..Default::default()
        };
        let v = chat_view(&p, vec![line]);
        assert_eq!(v[0].expired, ["igone0000001.png", "fgone0000001-b.txt"]);
        let json = serde_json::to_value(&v[0]).unwrap();
        assert_eq!(json["text"], "", "line fields stay flat");
        assert_eq!(json["expired"][1], "fgone0000001-b.txt");
    }

    #[test]
    fn model_list_refreshes_once_and_never_blocks_others() {
        const TABLE: &str = "provider  model  context  max-out  thinking  images\nopenai    gpt-y  400K     128K     no        yes\n";
        let cache = Mutex::new(ModelCache::default());
        let (started_tx, started) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let cache = &cache;
        std::thread::scope(|sc| {
            let slow = sc.spawn(move || {
                cached_models(cache, || {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    TABLE.to_string()
                })
            });
            started.recv().unwrap();
            // A refresh is running: other callers neither wait nor start a second `pi`.
            let t0 = std::time::Instant::now();
            assert!(cached_models(cache, || panic!("second refresh")).is_empty());
            assert!(t0.elapsed() < std::time::Duration::from_millis(500));
            release.send(()).unwrap();
            assert_eq!(slow.join().unwrap()[0].id, "openai/gpt-y");
        });
        // Fresh for 10 min: served from the cache.
        assert_eq!(cached_models(cache, || panic!("cached")).len(), 1);
        // A panicking refresh does not leave the flag set.
        let stale = Mutex::new(ModelCache::default());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cached_models(&stale, || panic!("pi died"))));
        assert_eq!(cached_models(&stale, || TABLE.to_string()).len(), 1);
    }

    #[test]
    fn list_models_ignores_notes() {
        let none = "No models available. Use /login to log into a provider via OAuth or API key. See:\n  /nix/store/x/docs/providers.md\n  /nix/store/x/docs/models.md\n";
        assert!(parse_list_models(none).is_empty());
        let table = "provider      model           context  max-out  thinking  images\nanthropic     claude-x        1M       128K     yes       yes\nopenai        gpt-y           400K     128K     no        yes\n\nWarning: something\n";
        let m = parse_list_models(table);
        assert_eq!(m.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["anthropic/claude-x", "openai/gpt-y"]);
        assert!(m[0].reasoning && m[1].thinking == ["off"]);
    }
}

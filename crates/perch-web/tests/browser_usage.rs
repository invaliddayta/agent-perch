//! Port of `test/usage-browser.ts` (and its `--unavailable` variant): the subscriptions panel and
//! the spend summary in the real WASM UI against the real Rust server. Offline: fake auth, the three
//! provider endpoints on a loopback fake (`PERCH_USAGE_*_URL`), spend from synthetic session logs. Widths 1440, 390 and 320.
//! `PERCH_TEST_SHOTS=DIR` saves a screenshot per width.

mod browser;
use browser::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const DAY: u64 = 24 * 3_600_000;

fn fixtures(root: &Path) {
    let now = now_ms();
    let rows: [(&str, &str, Option<f64>, u64); 7] = [
        ("sample-worker", "working", Some(1.25), now),
        ("second-worker", "idle", Some(2.5), now),
        ("ended-worker", "stopped", Some(10.0), now),
        ("archived-worker", "stopped", Some(22.5), now - 2 * DAY),
        ("offline-worker", "stopped", Some(0.0), now - 2 * DAY),
        ("unpriced-worker", "stopped", None, now - 2 * DAY),
        ("boss", "idle", Some(20.0), now),
    ];
    for (name, state, cost, updated) in rows {
        let dir = root.join("agents").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let session = cost.map(|_| dir.join("session").join(format!("{name}.jsonl")));
        if let (Some(file), Some(cost)) = (&session, cost) {
            let mut recs = vec![
                json!({"type": "session", "id": name}),
                json!({"type": "message", "id": "turn", "message": {"role": "assistant", "usage": {"cost": {"total": cost}}}}),
            ];
            if name == "boss" {
                let art = dir.join("session/subagent-artifacts");
                let charge = json!({"cost": {"total": 1}});
                recs.push(json!({"type": "compaction", "id": "compact1", "usage": charge}));
                recs.push(json!({"type": "usage", "id": "warm1", "kind": "cache_warm", "usage": charge}));
                write(&art.join("run_review_meta.json"), json!({"parentSessionId": name, "runId": "run", "agent": "review", "usage": {"cost": 1.5}}).to_string());
            }
            let mut text: String = recs.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n");
            text.push_str(if name == "boss" { "\n{\"type\":\"usage\"" } else { "\n" });
            write(file, text);
        }
        if name == "offline-worker" {
            write(&dir.join("node.json"), json!({"node": "fake-offline"}).to_string());
        }
        let mut st = json!({
            "name": name, "role": if name == "boss" { "boss" } else { "worker" }, "state": state,
            "pid": std::process::id(), "started": updated, "updated": updated, "heartbeat": now, "headline": "Synthetic fixture",
            "milestones": ["Synthetic milestone"], "completed": if name == "unpriced-worker" { 1 } else { 0 }, "pending": [], "activity": [],
        });
        if let Some(c) = cost {
            st["cost"] = json!(c);
        }
        if let Some(f) = &session {
            st["sessionFile"] = json!(f.to_string_lossy());
        }
        write(&dir.join("status.json"), st.to_string());
    }
}

/// The three provider endpoints on loopback. `down`: Mistral 503 (`--unavailable`).
fn provider(down: Arc<AtomicBool>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let reset = chrono_iso(now_ms() + 10 * 3_600_000);
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
            }
            let path = line.split(' ').nth(1).unwrap_or("").to_string();
            let down = down.load(Ordering::SeqCst);
            let (status, body) = match path.as_str() {
                "/claude" => (200, json!({"five_hour": {"utilization": 34, "resets_at": reset}, "seven_day": {"utilization": 43, "resets_at": reset}})),
                "/chatgpt" => (200, json!({"rate_limit": {"primary_window": {"used_percent": 54, "reset_at": reset}, "secondary_window": {"used_percent": 45, "reset_at": reset}}})),
                "/mistral" if down => (503, Value::Null),
                "/mistral" => (200, json!({"vibe_budget": {"usage_percentage": 37.25, "reset_at": reset}})),
                _ => (404, Value::Null),
            };
            let body = if body.is_null() { String::new() } else { body.to_string() };
            let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    format!("http://{addr}")
}

/// RFC 3339 in UTC for a ms timestamp (`new Date(ms).toISOString()`), without a date crate.
fn chrono_iso(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // civil-from-days (Howard Hinnant)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms % 1000)
}

const READ: &str = r#"(() => {
    const cards = [...document.querySelectorAll('.usage .usub')];
    const outline = e => ['borderRadius', 'padding', 'fontFamily', 'fontSize'].map(k => getComputedStyle(e)[k]).join('|');
    const summary = document.querySelector('.summary');
    return {
        cards: cards.map(c => ({
            name: c.querySelector('b').textContent, style: outline(c), height: c.getBoundingClientRect().height,
            stale: c.querySelector('.ustate')?.title,
            asof: c.querySelector('.uasof')?.textContent,
            windows: [...c.querySelectorAll('.ubar')].map(row => ({
                label: row.getAttribute('aria-label'), hasVisibleLabel: !!row.querySelector('.k'),
                value: row.querySelector('.v').textContent,
                reset: row.querySelector('.r').textContent, exact: row.querySelector('.r').title,
            })),
            readTime: !!c.querySelector('time,.udet'),
            overflow: c.scrollWidth > c.clientWidth + 1 || c.getBoundingClientRect().right > innerWidth + 1,
        })),
        counts: [...summary.querySelectorAll('.count')].map(c => [...c.children].map(e => e.textContent).join(' ')),
        spend: summary.querySelector('.summary-spend summary').textContent.trim(),
        spendLabel: summary.querySelector('.summary-spend summary').getAttribute('aria-label'),
        spendCollapsed: !summary.querySelector('.summary-spend').open,
        hasMachine: !!document.querySelector('.machine'),
        milestones: !!summary.querySelector('.progress, .pbar, .plabel'),
        workerProgress: !!document.querySelector('.card .ms'),
        summaryHeight: summary.getBoundingClientRect().height,
        summaryOverflow: summary.scrollWidth > summary.clientWidth + 1 || summary.getBoundingClientRect().right > innerWidth + 1,
    };
})()"#;

fn run(srv: &Server, unavailable: bool) {
    // Spend: scoped, currency-only, with partial coverage reported.
    let mut spend = Value::Null;
    wait_for("spend index", 15, || {
        spend = srv.state()["spend"].clone();
        spend.get("at").is_some_and(|a| a.as_u64().unwrap_or(0) > 0) && spend["pending"] == 1
    });
    let mut totals = spend.clone();
    totals.as_object_mut().unwrap().remove("at");
    assert_eq!(totals, json!({"usd": 59.75, "missing": 1, "mirrors": 1, "offline": 1, "index": "partial", "pending": 1, "staleInputs": 0}));

    let b = Browser::new("usage", &[]);
    b.open(&srv.url("/#/overview"));
    b.open(&srv.url("/#/overview"));
    b.wait(&format!(
        "[...document.querySelectorAll('.usage .usub')].length === 3 && [...document.querySelectorAll('.usage .usub')].slice(2, 3).every(c => {})",
        if unavailable { "c.querySelector('.ustate')?.textContent === 'unavailable'" } else { "!c.classList.contains('stale')" }
    ));
    for width in [1440u32, 390, 320] {
        b.viewport(width, 920);
        b.wait(&format!("innerWidth === {width} && !document.querySelector('.machine')"));
        let r = b.js(READ);
        let cards = r["cards"].as_array().unwrap();
        let names: Vec<&str> = cards.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Claude", "ChatGPT", "Mistral Vibe"]);
        let c0 = &cards[0];
        assert!(
            cards.iter().all(|c| c["style"] == c0["style"]
                && (c["height"].as_f64().unwrap() - c0["height"].as_f64().unwrap()).abs() <= 1.0
                && c["overflow"] == false
                && c["readTime"] == false
                && c["windows"].as_array().unwrap().iter().all(|w| w["hasVisibleLabel"] == false)),
            "{width}px cards: {}",
            serde_json::to_string(cards).unwrap()
        );
        let labels = |c: &Value| c["windows"].as_array().unwrap().iter().map(|w| w["label"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        for c in [&cards[0], &cards[1]] {
            assert_eq!(labels(c), ["5 h", "Week"], "{c}");
        }
        let m = &cards[2];
        assert_eq!(labels(m), ["Used"]);
        if let Ok(dir) = std::env::var("PERCH_TEST_SHOTS") {
            b.ab(&["screenshot", &format!("{dir}/usage-{width}{}.png", if unavailable { "-mistral-down" } else { "" })]);
        }
        if unavailable {
            assert!(m["stale"].as_str().unwrap_or("").contains("503"), "{m}");
            assert!(m["windows"].as_array().unwrap().iter().all(|w| w["value"] == "–" && w["reset"] == ""), "{m}");
        } else {
            let vals = |c: &Value| c["windows"].as_array().unwrap().iter().map(|w| w["value"].as_str().unwrap().to_string()).collect::<Vec<_>>();
            assert_eq!(vals(m), ["37.25%"]);
            for w in m["windows"].as_array().unwrap() {
                let reset = w["reset"].as_str().unwrap();
                assert!(!reset.is_empty() && !reset.starts_with("in "), "exact reset date on compact card: {w}");
                let exact = w["exact"].as_str().unwrap();
                assert!(exact.starts_with("Resets "), "{w}");
            }
        }
        assert_eq!(r["counts"], json!(["1 working", "1 idle"]));
        assert_eq!(r["spend"], "$59.75");
        assert_eq!(r["hasMachine"], false);
        assert!(r["spendLabel"].as_str().unwrap().contains("Overall Perch spend estimate"), "{r}");
        assert!(
            r["spendCollapsed"] == true
                && r["milestones"] == false
                && r["workerProgress"] == true
                && r["summaryOverflow"] == false
                && r["summaryHeight"].as_f64().unwrap() < 52.0,
            "{r}"
        );
        if width == 1440 {
            b.ab(&["focus", ".summary-spend summary"]);
            b.ab(&["press", "Enter"]);
        } else {
            b.click(".summary-spend summary");
        }
        b.wait_sel(".summary-spend[open] .spend-details");
        let scope = b.ab(&["get", "text", ".spend-details"]);
        let re = |p: &str| regex::RegexBuilder::new(p).dot_matches_new_line(true).build().unwrap();
        assert!(re(r"Estimated Perch usage \(USD\).*boss.*archived.*subagent").is_match(&scope), "{scope}");
        assert!(
            re(r"Not a bill.*missing, deleted, or expired records.*saved records beside adopted sessions or in custom locations can be excluded.*Partial coverage: 1 worker uses last-synced node data.*1 session log has an incomplete last entry.*1 tracked record.*attributed safely.*1 offline session").is_match(&scope),
            "{scope}"
        );
        assert!(b.js_bool("(() => { const r = document.querySelector('.spend-details').getBoundingClientRect(); return r.left >= 0 && r.right <= innerWidth; })()"));
        b.click(".summary-spend summary");
        b.wait("!document.querySelector('.summary-spend').open");
        eprintln!(
            "✓ {width}px: scoped currency-only total, accessible spend details, unchanged counts, quotas {}, no overflow",
            if unavailable { "unavailable" } else { "with resets" }
        );
    }
    b.click(".usage button.usub:first-child");
    b.wait("!!document.querySelector('.usage-sheet')");
    let det = b.ab(&["get", "text", ".usage-sheet"]);
    assert!(det.contains("read at"), "{det}");
    b.click(".usage-sheet button[aria-label='Close']");
    b.wait("!document.querySelector('.usage-sheet')");
    b.click(".usage button.usub:last-child");
    b.wait("!!document.querySelector('.usage-sheet')");
    let det = b.ab(&["get", "text", ".usage-sheet"]);
    assert!(det.contains("Claude and GPT models") && det.contains("as of "), "{det}");
    b.click(".usage-sheet button[aria-label='Close']");
    b.wait("!document.querySelector('.usage-sheet')");
    b.click(".usage .ushead button[aria-label='Refresh']");
    b.wait("!!document.querySelector(\".usage .ushead button[aria-label='Refresh']:not(:disabled)\")");
    assert!(b.page_errors().is_empty(), "{:?}", b.page_errors());
    eprintln!("✓ Detail sheet and manual refresh remain available");
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn usage_and_spend_in_the_browser() {
    let root = short_tmp("usage");
    let home = root.path().to_path_buf();
    let down = Arc::new(AtomicBool::new(false));
    let url = provider(down.clone());
    let auth = home.join("auth.json");
    let (c, ch, m) = (format!("{url}/claude"), format!("{url}/chatgpt"), format!("{url}/mistral"));
    isolate(&[
        ("PERCH_USAGE_AUTH", auth.to_str().unwrap()),
        ("PI_CODING_AGENT_DIR", home.to_str().unwrap()),
        ("PERCH_USAGE_CLAUDE_URL", &c),
        ("PERCH_USAGE_CHATGPT_URL", &ch),
        ("PERCH_USAGE_MISTRAL_URL", &m),
    ]);
    need_browser!();
    let dist = dist();
    fixtures(&home);
    let hour = 3_600_000;
    write(
        &auth,
        json!({
            "anthropic": {"access": "fake", "expires": now_ms() + hour},
            "openai-codex": {"access": "fake", "accountId": "test", "expires": now_ms() + hour},
            "mistral": {"type": "oauth", "access": "fake", "refresh": "", "expires": 4_102_444_800_000u64},
        })
        .to_string(),
    );
    std::fs::set_permissions(&auth, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mk = || {
        let mut cfg = config(&home);
        cfg.usage_offline = false;
        cfg.background = true; // the spend index scans as on a real dashboard
        Server::start(&home, &dist, 0, cfg)
    };
    {
        let srv = mk();
        run(&srv, false);
    }
    down.store(true, Ordering::SeqCst);
    let srv = mk();
    run(&srv, true);
}

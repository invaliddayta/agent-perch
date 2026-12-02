//! The Boss chat opens at the newest line (perch-chat-scroll, 25 Nov): on first load, after a
//! reload, after overview -> Boss, terminal -> Boss and closing a worker sheet, on a phone
//! (390×844) and a wide desktop (1440×900, docked chat), with a long chat of images, collapsed
//! activity runs, a question and approval cards pinned over it. Content that lands late keeps it
//! at the end until the user scrolls up; a position the user scrolled to is kept when the chat
//! is opened again in the same page, but a reload starts at the end again.
//!
//! The regression this guards: the scroll event of the chat's own follow was read as the user
//! scrolling away when more content (a second image) landed before it fired, so following
//! stopped and every later open started mid-way or at the top.

mod browser;
use browser::*;
use serde_json::json;

/// Distance of the list's end from its visible bottom, the newest line's bottom against it, and
/// whether the "Newest" button shows.
const PROBE: &str = r#"(() => {
    const e = document.querySelector('.view.chat .msgs');
    if (!e) return null;
    const last = [...e.querySelectorAll('.msg')].pop();
    return { dist: Math.round(e.scrollHeight - e.scrollTop - e.clientHeight), top: Math.round(e.scrollTop),
             max: e.scrollHeight - e.clientHeight, newest: Math.round(last.getBoundingClientRect().bottom - e.getBoundingClientRect().bottom),
             jump: !!e.querySelector('.jump'), text: last.innerText };
})()"#;

const AT_END: &str = "(e => !!e && e.querySelectorAll('.msg').length > 100 && e.scrollHeight - e.scrollTop - e.clientHeight < 24 && !e.querySelector('.jump'))(document.querySelector('.view.chat .msgs'))";

/// Late content in two steps, the way two images of one message land: the first grows the list
/// (the chat follows it), the second lands after that follow but before its scroll event fires.
const LATE: &str = r#"(async () => {
    const e = document.querySelector('.view.chat .msgs');
    const b = [...e.querySelectorAll('.msg .bubble')].pop();
    b.style.paddingBottom = '200px';
    await new Promise(r => requestAnimationFrame(() => setTimeout(() => { b.style.paddingTop = '300px'; r(); }, 0)));
    await new Promise(r => setTimeout(r, 400));
    const res = { dist: Math.round(e.scrollHeight - e.scrollTop - e.clientHeight), top: Math.round(e.scrollTop), jump: !!e.querySelector('.jump') };
    b.style.paddingBottom = ''; b.style.paddingTop = '';
    return res;
})()"#;

fn png() -> Vec<u8> {
    base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
    )
    .unwrap()
}

fn seed(home: &std::path::Path) {
    worker(home, "boss", "idle", "Synthetic boss");
    worker(home, "alpha", "working", "Alpha");
    worker(home, "beta", "idle", "Beta");
    for i in 0..4 {
        write(&home.join(format!("media/iscroll{i}.png")), png());
    }
    let mut t = now_ms() - 200 * 60_000;
    let mut lines = Vec::new();
    let mut add = |dt: u64, mut l: serde_json::Value| {
        t += dt;
        l["ts"] = json!(t);
        lines.push(l);
    };
    let para = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore. ";
    for i in 0..60 {
        add(45_000, json!({"from": "user", "text": format!("Message {i}")}));
        let text = if i % 7 == 3 { format!("Reply {i}:\n\n```\nfn main() {{ println!(\"{i}\"); }}\n```\n\n| a | b |\n|---|---|\n| {i} | x |") } else { format!("Reply {i}: {}", para.repeat(1 + i % 3)) };
        add(45_000, json!({"from": "boss", "text": text}));
        if i % 9 == 4 {
            add(45_000, json!({"from": "user", "text": format!("Screenshot {i}"), "images": [format!("iscroll{}.png", i % 4)]}));
        }
        if i % 10 == 6 {
            for k in 0..5 {
                add(2_000, json!({"from": "act", "text": format!("ended w{i}-{k}"), "worker": format!("w{i}-{k}")}));
            }
        }
    }
    for k in 0..4 {
        add(1_000, json!({"from": "act", "text": format!("started late{k}"), "worker": format!("late{k}")}));
    }
    add(
        10_000,
        json!({
            "from": "act",
            "text": "answered expense-report: Boss: RESULT SENT_VERIFIED, path=/home/dev/workflows/very/long/unbroken/directory/segment/without/spaces/register_2026_11_30.csv Message-ID <17960746424982734982374982374@mail.example.invalid>",
            "worker": "expense-report"
        }),
    );
    add(
        15_000,
        json!({
            "from": "boss",
            "text": "Overflow check: `/home/dev/workflows/workstation/extremely-long-unspaced-path-that-must-wrap-cleanly/subdir/file.rs` and https://example.invalid/super/long/unbroken/url/segment/that/must/not/push/mobile/chat/sideways\n\n```rust\nlet very_long_code_line = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\";\n```\n\n| column_one | column_two | column_three | column_four | column_five |\n|---|---|---|---|---|\n| value_alpha_12345 | value_beta_12345 | value_gamma_12345 | value_delta_12345 | value_epsilon_12345 |"
        }),
    );
    add(45_000, json!({"from": "user", "text": "Last screenshots", "images": ["iscroll0.png", "iscroll1.png"]}));
    add(45_000, json!({"from": "boss", "text": "NEWEST-LINE: the newest message."}));
    write(&home.join("chat.jsonl"), lines.iter().map(|l| format!("{l}\n")).collect::<String>());
    write(&home.join("questions/q-scroll.json"), json!({"id": "q-scroll", "ts": now_ms(), "question": "Which option should alpha take?", "options": ["First", "Second"]}).to_string());
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn boss_chat_opens_at_the_newest_line() {
    let sock = isolate(&[]);
    need_browser!();
    let dist = dist();
    let root = short_tmp("scr");
    let home = root.path().join("home");
    let _tmux = Tmux::new(&sock, &["boss", "alpha", "beta"]);
    seed(&home);
    let srv = Server::start(&home, &dist, 0, config(&home));
    // Approval cards pinned over the phone's chat: one the phone can answer, one laptop-only.
    for req in [
        json!({"id": "req-scroll-1", "worker": "alpha", "host": "workstation", "kind": "lease", "entry": "Agents/Some entry", "purpose": "Authority-only request"}),
        json!({"id": "test-scroll-2", "test": true, "kind": "lease", "entry": "test/perch-approval-test", "purpose": "Phone-answerable request"}),
    ] {
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, req.to_string());
        let (st, _, body) = http(srv.addr, "POST", "/api/approvals", &[("content-type", "application/json")], json!({"b": b64, "sig": "AAAA"}).to_string().as_bytes());
        assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    }

    let b = Browser::new("scr", &[]);
    let at_end = |what: &str| {
        if b.try_ab(&["wait", "--timeout", "8000", "--fn", AT_END]).is_err() {
            panic!("{what}: the Boss chat is not at the newest line: {}\n{}", b.js(PROBE), b.diag());
        }
        let p = b.js(PROBE);
        assert!(p["newest"].as_i64().unwrap() <= 1, "{what}: newest line hidden: {p}");
    };
    let go = |hash: &str| {
        b.js(&format!("location.hash = {}; true", js_str(hash)));
    };
    for (w, h) in [(390, 844), (1440, 900)] {
        let phone = w < 900;
        b.viewport(w, h);
        b.open(&srv.url("/#/boss"));
        b.wait(&format!("innerWidth === {w} && !!document.querySelector('.view.chat .msgs .msg')"));
        if phone {
            b.wait("document.querySelectorAll('.pinned .acard').length === 1 && !!document.querySelector('.pinned .alaptop')");
        }
        b.wait("document.querySelectorAll('.view.chat details.act-group').length >= 6 && document.querySelectorAll('.view.chat .thumb img').length >= 9");
        b.wait("[...document.querySelectorAll('.view.chat .thumb img')].slice(-2).every(i => i.complete && i.naturalWidth > 0)");
        at_end(&format!("{w}: first load"));
        // (the phone pass adds a line through the worker strip below)
        assert!(!phone || b.js(PROBE)["text"].as_str().unwrap().contains("NEWEST-LINE"), "{w}: {}", b.js(PROBE));

        let late = b.js(LATE);
        assert!(late["dist"].as_i64().unwrap() < 24 && late["jump"] == false, "{w}: late content left the chat short of the end: {late}");
        at_end(&format!("{w}: after late content"));

        b.ab(&["reload"]);
        at_end(&format!("{w}: reload"));
        b.js(LATE);
        at_end(&format!("{w}: reload + late content"));

        if phone {
            go("#/overview");
            b.wait("!!document.querySelector('.view.overview') && !document.querySelector('.view.chat')");
            go("#/boss");
            at_end("overview -> Boss");
        }
        go("#/t/alpha");
        b.wait_ms("!!document.querySelector('.xhost canvas')", 20_000);
        go("#/boss");
        at_end(&format!("{w}: terminal -> Boss"));
        if phone {
            // A worker sheet opened from Overview, then closed, then returning to Boss chat.
            go("#/overview");
            b.wait("!!document.querySelector('.view.overview .card')");
            b.click_el(".view.overview .card"); // below the fold when three cards need the user
            b.wait("!!document.querySelector('.sheet')");
            b.click(".sheet button[aria-label='Close']");
            b.wait("!document.querySelector('.sheet')");
            go("#/boss");
            at_end("worker sheet -> Boss");
        }

        // Scrolled up by the user: late content leaves the position alone, the jump button shows,
        // and opening the chat again in this page returns there.
        b.js("(e => { e.scrollTop = e.scrollHeight - e.clientHeight - 3000; true })(document.querySelector('.view.chat .msgs'))");
        b.wait("!!document.querySelector('.view.chat .jump')");
        let up = b.js(PROBE)["top"].as_i64().unwrap();
        let late = b.js(LATE);
        assert!((late["top"].as_i64().unwrap() - up).abs() <= 1 && late["jump"] == true, "{w}: late content moved a chat the user scrolled up: {late}, was {up}");
        if phone {
            go("#/overview");
            b.wait("!document.querySelector('.view.chat')");
            go("#/boss");
            b.wait("!!document.querySelector('.view.chat .msgs .msg')");
            b.wait(&format!("(e => Math.abs(e.scrollTop - {up}) <= 1 && !!e.querySelector('.jump'))(document.querySelector('.view.chat .msgs'))"));
        }
        // The jump button goes back to the end and follows again.
        b.click(".view.chat .jump");
        at_end(&format!("{w}: Newest button"));
        b.js(LATE);
        at_end(&format!("{w}: Newest button + late content"));

        // Scrolled up, then a reload: at the end again.
        b.js("(e => { e.scrollTop = 0; true })(document.querySelector('.view.chat .msgs'))");
        b.wait("!!document.querySelector('.view.chat .jump')");
        b.ab(&["reload"]);
        at_end(&format!("{w}: reload after scrolling up"));

        if phone {
            // 1. No horizontal overflow on phone (390×844) even with long paths, URLs, wide code
            //    blocks, wide tables, and long activity notes; symmetric left/right padding.
            let ov = b.js(r#"(() => {
                const msgs = document.querySelector('.view.chat .msgs');
                const inner = document.querySelector('.view.chat .msgs-in');
                const cs = getComputedStyle(msgs);
                msgs.scrollLeft = 999;
                const sl = msgs.scrollLeft;
                const mr = msgs.getBoundingClientRect();
                let worstRight = 0;
                for (const el of msgs.querySelectorAll('.msg, .msg .bubble, .act, .md pre, .md .tbl')) {
                    const r = el.getBoundingClientRect();
                    if (r.right > worstRight) worstRight = r.right;
                }
                const longPre = [...msgs.querySelectorAll('.md pre')].find(p => p.textContent.includes('very_long_code_line'));
                return {
                    docOverflow: document.documentElement.scrollWidth > window.innerWidth,
                    msgsSW: msgs.scrollWidth,
                    msgsCW: msgs.clientWidth,
                    innerSW: inner.scrollWidth,
                    innerCW: inner.clientWidth,
                    scrollLeftAfterTry: sl,
                    padL: cs.paddingLeft,
                    padR: cs.paddingRight,
                    rightOverflowPx: Math.round(worstRight - mr.right),
                    preContained: !!longPre && longPre.getBoundingClientRect().right <= mr.right + 1 && longPre.scrollWidth > longPre.clientWidth,
                };
            })()"#);
            assert_eq!(ov["docOverflow"], false, "phone doc horizontal overflow: {ov}");
            assert!(
                ov["msgsSW"].as_i64().unwrap() <= ov["msgsCW"].as_i64().unwrap(),
                "phone .msgs horizontal overflow: {ov}"
            );
            assert!(
                ov["innerSW"].as_i64().unwrap() <= ov["innerCW"].as_i64().unwrap(),
                "phone .msgs-in horizontal overflow: {ov}"
            );
            assert_eq!(ov["scrollLeftAfterTry"], 0, "phone .msgs scrolled sideways: {ov}");
            assert_eq!(ov["padL"], ov["padR"], "phone .msgs padding asymmetric: {ov}");
            assert!(ov["rightOverflowPx"].as_i64().unwrap() <= 1, "phone child overflowed right edge: {ov}");
            assert_eq!(ov["preContained"], true, "phone code block not contained/scrollable inside its box: {ov}");

            // 2. Sending from scrolled-up position (even with a multi-line message whose composer
            //    grows and then shrinks on send) snaps to bottom and stays pinned.
            b.js("(e => { e.scrollTop = 0; true })(document.querySelector('.view.chat .msgs'))");
            b.wait("!!document.querySelector('.view.chat .jump')");
            b.js(r#"(() => {
                const ta = document.querySelector('.composer textarea');
                ta.value = 'Line 1\nLine 2\nLine 3\nLine 4 sent from top';
                ta.dispatchEvent(new Event('input', { bubbles: true }));
                return true;
            })()"#);
            b.wait("!document.querySelector('.composer .sendbtn').disabled");
            b.click(".composer .sendbtn");
            b.wait("[...document.querySelectorAll('.view.chat .msg.user .bubble')].some(el => el.innerText.includes('sent from top'))");
            at_end("phone: send from top snaps to bottom");
            let late_after_send = b.js(LATE);
            assert!(
                late_after_send["dist"].as_i64().unwrap() < 48 && late_after_send["jump"] == false,
                "phone: late content after send unpinned chat: {late_after_send}"
            );

            // 3. Re-entering the chat after >3 min away (tab switch and app resume) defaults back
            //    to the bottom instead of restoring a stale mid-history scrollTop.
            b.js("(e => { e.scrollTop = 400; true })(document.querySelector('.view.chat .msgs'))");
            b.wait("!!document.querySelector('.view.chat .jump')");
            b.js("window.__perchOrigNow = Date.now; Date.now = () => window.__perchOrigNow() + 240000; true");
            go("#/overview");
            b.wait("!document.querySelector('.view.chat')");
            go("#/boss");
            at_end("phone: tab re-entry after >3 min returns to bottom");

            // App resume (visibilitychange) after >3 min away while on Boss tab also snaps to bottom.
            b.js("(e => { e.scrollTop = 400; true })(document.querySelector('.view.chat .msgs'))");
            b.wait("!!document.querySelector('.view.chat .jump')");
            b.js("Date.now = () => window.__perchOrigNow() + 500000; document.dispatchEvent(new Event('visibilitychange')); true");
            at_end("phone: app resume after >3 min returns to bottom");
            b.js("Date.now = window.__perchOrigNow; delete window.__perchOrigNow; true");
        }

        let (pe, ce) = (b.page_errors(), b.console_errors());
        assert!(pe.is_empty() && ce.is_empty(), "{w}: page errors {pe:?}, console errors {ce:?}");
        eprintln!("✓ {w}×{h}: the Boss chat opens at the newest line");
    }
}

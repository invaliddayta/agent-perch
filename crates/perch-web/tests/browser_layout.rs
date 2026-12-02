//! Acceptance row U-1 (no single TS counterpart; TS checked parts of it in usage-browser.ts and
//! glb-review.ts): every view of the real WASM UI renders on phones (390×844, 320×667) and
//! desktops (1440×900, 1360×900) without horizontal overflow
//! (`document.documentElement.scrollWidth <= innerWidth`; no visible element sticks out of the
//! viewport unless it sits in a box that scrolls sideways by design (code, tables, attachment
//! strips, terminal) or a small clipping box (ellipsis); no wide box overflows sideways, since
//! html/body/.main clip with `overflow: hidden` and would hide it) and without page or console
//! errors.
//! Views: Overview (summary, subscriptions, reviews, collapsible devices, needs-you, workers,
//! ended), Boss chat, Worker sheet, Approvals, Settings (lazy chunk), terminal picker and a
//! live terminal (lazy chunk, PTY on the test's own tmux socket), an opened image review.

mod browser;
use browser::*;
use serde_json::json;

const PROBE: &str = r#"(() => {
    const iw = innerWidth;
    // Boxes that scroll sideways by design: code blocks, tables, the attachment strips, the terminal.
    const SIDEWAYS = 'pre, .tbl, .pending, .xhost, .xwrap, .keybar';
    const ok = (e) => {
        for (let p = e.parentElement; p && p !== document.documentElement; p = p.parentElement) {
            if (p.matches(SIDEWAYS)) return true;
            const o = getComputedStyle(p).overflowX;
            if (o === 'hidden' || o === 'clip') {
                const b = p.getBoundingClientRect();
                if (b.right <= iw + 1 && b.left >= -1 && b.width < iw * 0.9) return true; // ellipsis, cropped thumbs
            }
        }
        return false;
    };
    const out = [];
    for (const e of document.querySelectorAll('body *')) {
        const r = e.getBoundingClientRect();
        if (!r.width || !r.height || getComputedStyle(e).visibility === 'hidden') continue;
        if ((r.right > iw + 1 || r.left < -1) && !ok(e)) out.push(`${e.tagName.toLowerCase()}.${e.className} ${Math.round(r.left)}..${Math.round(r.right)}`);
    }
    // No box scrolls (or hides) sideways unless it is meant to (ellipsis text is).
    const boxes = [...document.querySelectorAll('body *')].filter(e => { const c = getComputedStyle(e); return !e.matches(SIDEWAYS) && c.overflowX !== 'visible' && c.textOverflow !== 'ellipsis' && e.clientWidth > iw * 0.5 && e.scrollWidth > e.clientWidth + 1; })
        .map(e => `${e.tagName.toLowerCase()}.${e.className} ${e.scrollWidth}>${e.clientWidth}`);
    return { sw: document.documentElement.scrollWidth, iw, out: out.slice(0, 10), boxes: boxes.slice(0, 10) };
})()"#;

fn png() -> Vec<u8> {
    // 1×1 PNG (the TS fixtures' tiny image)
    base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
    )
    .unwrap()
}

fn seed(home: &std::path::Path, root: &std::path::Path) {
    worker(home, "boss", "idle", "Synthetic boss");
    worker(
        home,
        "alpha",
        "working",
        "A deliberately long headline that has to wrap on a 320 px phone without pushing anything sideways: supercalifragilisticexpialidocious",
    );
    worker(home, "beta", "idle", "Short");
    let ts = now_ms();
    let lines = [
        json!({"ts": ts - 60_000, "from": "user", "text": "Please check https://example.invalid/a/really/long/path/without/any/break/points/at/all/0123456789abcdefghijklmnopqrstuvwxyz"}),
        json!({"ts": ts - 50_000, "from": "boss", "text": "Here is a table and code:\n\n| a | b | c |\n|---|---|---|\n| one | two | three |\n\n```\nfn main() { println!(\"a very long line of code that should scroll inside its own box and not the page\"); }\n```\n\nAnd `inline code`."}),
        json!({"ts": ts - 40_000, "from": "boss", "text": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}),
    ];
    write(&home.join("chat.jsonl"), lines.iter().map(|l| format!("{l}\n")).collect::<String>());
    write(&home.join("questions/q-layout.json"), json!({"id": "q-layout", "ts": ts, "question": "Which of the two options should alpha take for the deployment?", "options": ["First option", "Second option"]}).to_string());
    let img = root.join("schematic.png");
    std::fs::write(&img, png()).unwrap();
    let paths = perch_core::paths::Paths::new(home.to_path_buf());
    perch_core::reviews::add_review(&paths, "Schematic review", "Check the schematic image at every width", "alpha", &[img.as_path()]).unwrap();
    perch_core::schedule::add_one_off(
        &paths,
        "+2h",
        "alpha",
        "Check long scheduled message wrapping cleanly on 320px phone without horizontal overflow: https://example.invalid/superlongurltoken0123456789",
        Some("layout-soon".into()),
        None,
        "boss",
        ts,
    )
    .unwrap();
    perch_core::schedule::ensure_boss_heartbeat(&paths, ts).unwrap();
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn every_view_fits_phone_and_desktop() {
    let sock = isolate(&[]);
    need_browser!();
    let dist = dist();
    let root = short_tmp("lay");
    let home = root.path().join("home");
    let _tmux = Tmux::new(&sock, &["boss", "alpha", "beta", "scratch"]);
    seed(&home, root.path());
    let mut cfg = config(&home);
    cfg.background = true; // devices, resources and spend as on a real dashboard
    let srv = Server::start(&home, &dist, 0, cfg);
    // An open approval request (agent → phone), queued through the real route.
    let req = json!({"id": "req-layout-1", "worker": "alpha", "host": "workstation", "kind": "lease", "entry": "Agents/A rather long entry name for layout", "purpose": "Deploy the staging service with a deliberately long purpose text"});
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, req.to_string());
    let (st, _, body) = http(srv.addr, "POST", "/api/approvals", &[("content-type", "application/json")], json!({"b": b64, "sig": "AAAA"}).to_string().as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    // One the phone can answer (a test request carries its own blob); the one above has no blob on
    // the phone, so only the laptop can answer it.
    let req = json!({"id": "test-layout-2", "test": true, "kind": "lease", "entry": "test/perch-approval-test", "purpose": "Phone-answerable request"});
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, req.to_string());
    let (st, _, _) = http(srv.addr, "POST", "/api/approvals", &[("content-type", "application/json")], json!({"b": b64, "sig": "AAAA"}).to_string().as_bytes());
    assert_eq!(st, 200);
    let s = srv.state();
    let lo = |id: &str| s["approvals"].as_array().unwrap().iter().find(|x| x["id"] == id).map(|x| x.get("laptopOnly").cloned());
    assert_eq!((lo("req-layout-1"), lo("test-layout-2")), (Some(Some(json!(true))), Some(None)), "{s}");
    assert_eq!(s["workers"].as_array().unwrap().len(), 2, "{s}");
    assert!(s["workers"].as_array().unwrap().iter().all(|w| w["state"] != "dead"), "fixtures alive: {s}");

    let b = Browser::new("lay", &[]);
    b.open(&srv.url("/#/overview"));
    b.open(&srv.url("/#/overview"));
    let mut checked = 0;
    for (w, h) in [(390, 844), (320, 667), (1440, 900), (1360, 900)] {
        b.viewport(w, h);
        let phone = w < 900;
        b.open(&srv.url("/#/overview"));
        b.wait(&format!("innerWidth === {w} && !!document.querySelector('.app.{}')", if phone { "phone" } else { "desk" }));
        b.clear_logs();
        let mut check = |view: &str| {
            let r = b.js(PROBE);
            assert!(r["sw"].as_u64() <= r["iw"].as_u64(), "{w}×{h} {view}: horizontal overflow {r}");
            assert!(r["out"].as_array().unwrap().is_empty(), "{w}×{h} {view}: elements outside the viewport {r}");
            assert!(r["boxes"].as_array().unwrap().is_empty(), "{w}×{h} {view}: boxes overflowing sideways {r}");
            let (pe, ce) = (b.page_errors(), b.console_errors());
            assert!(pe.is_empty() && ce.is_empty(), "{w}×{h} {view}: page errors {pe:?}, console errors {ce:?}");
            // UI_SHOTS=<dir>: keep a screenshot of every checked view (for design passes).
            if let Ok(dir) = std::env::var("UI_SHOTS") {
                let name: String = view.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
                b.ab(&["screenshot", &format!("{dir}/{w}-{name}.png")]);
            }
            checked += 1;
        };

        // Overview: subscriptions first, then reviews/needs, then Workers heading -> summary -> cards, the device list, ended.
        // No "Last 12 hours" timeline, no "Other tmux sessions" / Adopt UI, no Archive.
        b.open(&srv.url("/#/overview"));
        b.wait("!!document.querySelector('.view.overview .summary .counts')");
        b.wait("document.querySelectorAll('.usage .usub').length >= 1");
        b.wait("!!document.querySelector('.review-card') && document.querySelectorAll('.view.overview .card').length === 2");
        // A device row: icon with its state dot, name, then CPU / RAM (GPU if any) as numbers over mini meters. No device pill above Workers.
        b.wait("document.querySelectorAll('.list.devs .drow .dmetrics .dmet .meter').length >= 2 && !!document.querySelector('.drow .dico .dot') && !document.querySelector('.dbars') && !document.querySelector('.machine') && !document.querySelector('.archive') && !document.querySelector('.nodes')");
        b.wait("!document.querySelector('.panel, .tl, .others, .other, .adopt') && !document.body.innerText.includes('Other tmux') && !document.body.innerText.includes('Adopt as worker')");
        b.wait("!!document.querySelector('.qcard') && document.body.innerText.includes('Deploy the staging service')");
        // Summary bar sits inside Workers section: directly below the Workers heading and above the worker cards.
        b.wait("(() => { const sec = document.querySelector('.workers-sec'); const h = sec?.querySelector('.sh'), s = sec?.querySelector('.summary'), c = sec?.querySelector('.cards'); return !!(h && s && c && (h.compareDocumentPosition(s) & 4) && (s.compareDocumentPosition(c) & 4)); })()");
        check("overview");

        // A device row does not expand: a tap opens the device sheet (the worker sheet's pattern) with every reading.
        b.click_el(".drow");
        b.wait("!!document.querySelector('.sheet.device-sheet .dbars .dbar') && !!document.querySelector('.device-sheet header .chip') && !document.querySelector('.drow .dbars')");
        check("device sheet");
        b.click(".device-sheet button[aria-label='Close']");
        b.wait("!document.querySelector('.device-sheet')");

        // Usage detail sheet.
        b.click_el(".usage .usub");
        b.wait("!!document.querySelector('.usage-sheet')");
        check("usage sheet");
        b.click(".usage-sheet button[aria-label='Close']");
        b.wait("!document.querySelector('.usage-sheet')");

        // An image review opened.
        b.click_el(".review-file summary");
        b.wait_sel(".review-file[open] img");
        b.wait("[...document.querySelectorAll('.review-file[open] img')].every(i => i.complete && i.naturalWidth > 0)");
        check("review (image open)");
        b.click_el(".review-file summary");

        // Worker sheet.
        b.click_el(".view.overview .card");
        b.wait("!!document.querySelector('.sheet')");
        check("worker sheet");
        b.click(".sheet button[aria-label='Close']");
        b.wait("!document.querySelector('.sheet')");

        // Boss chat (on a wide screen the chat is docked beside the overview).
        b.open(&srv.url("/#/boss"));
        b.wait("document.querySelectorAll('.msg').length >= 3 && !!document.querySelector('.composer textarea')");
        b.wait("!!document.querySelector('.msg .tbl, .msg table') && !!document.querySelector('.msg pre')");
        // Mobile boss chat has no top worker strip; pinned approvals sit cleanly above the composer.
        if phone {
            b.wait("!document.querySelector('.wstrip')");
            b.wait("document.querySelectorAll('.pinned .acard').length === 1 && document.querySelector('.pinned .acard').innerText.includes('Phone-answerable')");
            b.wait("(x => !!x && x.innerText.includes('1 request waits for the laptop') && x.getAttribute('href') === '#/approvals')(document.querySelector('.pinned .alaptop'))");
        }
        check("boss chat");

        // New-recurring-only badge: no badge by default; setting an older seen marker shows badge
        // for boss-heartbeat (recurring only, not layout-soon one-off), and visiting #/scheduled clears it.
        b.js("localStorage.setItem('perch-sched-seen', '1')");
        b.open(&srv.url("/#/overview"));
        b.wait(r##"!!document.querySelector('a[href="#/scheduled"] .badge') && document.querySelector('a[href="#/scheduled"] .badge').textContent.trim() === '1'"##);

        b.open(&srv.url("/#/scheduled"));
        b.wait("!!document.querySelector('.scheduled-view header.vh') && !document.querySelector('.scheduled-view .scard.soon') && !document.querySelector('.scheduled-view .scard .dot') && !!document.querySelector('.scheduled-view .scard .stime-pill .sico svg') && ![...document.querySelectorAll('.scheduled-view .sh')].some(h => h.textContent.includes('(') || h.textContent.toLowerCase().includes('failed')) && document.body.textContent.includes('Recurring') && document.body.textContent.includes('One-off') && document.body.innerText.includes('layout-soon')");
        b.wait(r##"!document.querySelector('a[href="#/scheduled"] .badge')"##);
        check("scheduled");
        // Tap a card to open the detail sheet with Run now + Cancel, verify no overflow, then close.
        b.click_el(".scheduled-view .scard");
        b.wait("!!document.querySelector('.sched-sheet') && document.querySelector('.sched-sheet').innerText.includes('Run now') && document.querySelector('.sched-sheet').innerText.includes('Cancel')");
        check("scheduled sheet");
        b.click(".sched-sheet button[aria-label='Close']");
        b.wait("!document.querySelector('.sched-sheet')");
        // Leaving #/scheduled keeps the badge cleared.
        b.open(&srv.url("/#/overview"));
        b.wait(r##"!document.querySelector('a[href="#/scheduled"] .badge')"##);

        b.open(&srv.url("/#/approvals"));
        b.wait("document.body.innerText.includes('Deploy the staging service') && !!document.querySelector('.view')");
        b.wait("(x => !!x && x.innerText.includes('Not on the phone yet') && !x.querySelector('.btn.go'))(document.querySelector('.acard.laptop'))");
        check("approvals");

        b.open(&srv.url("/#/settings"));
        b.wait_ms("!!document.querySelector('.lazy-host .set .group .setrow') && !document.querySelector('.device-set') && !!document.querySelector('#recovery-info') && !!document.querySelector('.recovery .rec-desc') && !!document.querySelector('.recovery .btn.rec-btn') && !!document.querySelector('.recovery .micbtn') && !document.querySelector('#recovery-target') && !document.querySelector('.provs') && document.querySelector('.lazy-host .pad.narrow')?.lastElementChild?.classList.contains('recovery')", 20_000);
        check("settings");

        b.open(&srv.url("/#/t"));
        b.wait("!!document.querySelector('.tpick, .view') && !document.querySelector('.sgroup') && !document.body.innerText.includes('scratch')");
        check("terminal picker");

        b.open(&srv.url("/#/t/alpha"));
        b.wait_ms("!!document.querySelector('.xhost canvas') && !document.querySelector('.xerr')", 20_000);
        // The grid starts at tmux's 80 columns and then fits the screen (tmux resizes to us).
        b.wait("(x => x.scrollWidth <= x.clientWidth + 1)(document.querySelector('.xterm'))");
        check("terminal");
        eprintln!("✓ {w}×{h}: every view renders, no overflow, no errors");
    }
    assert_eq!(checked, 4 * 12);
}

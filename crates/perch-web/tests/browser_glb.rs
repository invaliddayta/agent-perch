//! Port of `test/glb-review.ts --browser`: GLB review files in the real UI with the lazily loaded
//! `perch-viewer` wasm, WebGL on SwiftShader. Fixtures are the TS synthetic CAD (5 parts, mm,
//! Z-up, authored explode, HTML in a label and the summary) and PCB (meter scale, +Y up) GLBs.
//!
//! Per width (1360 desktop, 390 phone with real CDP touch input): the viewer chunk and the GLB
//! are not fetched before a model opens; authored explode, 5 parts, no HTML execution, literal
//! label/summary text, `touch-action: none`, fits the width; one-finger orbit and two-finger pinch
//! change the model-view matrix (phone); the explode slider moves parts; hide/isolate/show-all;
//! fullscreen + camera preset + close; a second model while one is open shows "Only one" without a
//! fetch or a WebGL context; four open/close cycles release every context; a failed first draw
//! and a lost context dispose canvas and context; closing during a pending body read aborts it and
//! makes no late context; an idle viewer stops drawing; no request leaves the origin; Enter
//! (desktop) / tap (phone) sends feedback that reaches the boss inbox with a `media.glb` snapshot
//! (0600, byte-identical) while the sibling file stays live; a stored file corrupted to invalid
//! magic shows "Not a valid GLB"; marking the rest reviewed retires the card. Plus the server side
//! the browser relies on: `model/gltf-binary`, a stored symlink is refused. The lane's real CAD
//! fixture (or `PERCH_REAL_CAD_GLB`/`PERCH_REAL_PCB_GLB`) renders too. A second test opens and
//! closes the viewer 20 times and bounds WebGL contexts and JS heap growth.

mod browser;
use browser::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

fn b64(s: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

fn inbox(home: &Path, agent: &str) -> Vec<Value> {
    let dir = home.join(format!("agents/{agent}/inbox"));
    let mut names: Vec<PathBuf> = std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    names.sort();
    names.iter().filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok()).collect()
}

/// Where the review store keeps file `index` of review `id` (`reviews/<slot>/<id>-<index>`).
fn stored(home: &Path, id: &str, index: usize) -> PathBuf {
    for slot in std::fs::read_dir(home.join("reviews")).unwrap().flatten() {
        let p = slot.path().join(format!("{id}-{index}"));
        if p.symlink_metadata().is_ok() {
            return p;
        }
    }
    panic!("no stored file {id}-{index}");
}

/// One finger rotates; a separate two-finger gesture zooms (`touch()` in the TS test).
fn touch(cdp: &mut Cdp, x: f64, y: f64, pinch: bool) {
    cdp.call("Emulation.setTouchEmulationEnabled", json!({"enabled": true, "maxTouchPoints": 2}));
    let mut fire = |typ: &str, xs: &[f64]| {
        let pts: Vec<Value> = xs.iter().enumerate().map(|(id, dx)| json!({"x": x + dx, "y": y, "id": id})).collect();
        cdp.call("Input.dispatchTouchEvent", json!({"type": typ, "touchPoints": pts}));
    };
    fire("touchStart", if pinch { &[-23., 23.] } else { &[0.] });
    fire("touchMove", if pinch { &[-51., 51.] } else { &[36.] });
    fire("touchEnd", &[]);
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn glb_review_in_chromium() {
    let sock = isolate(&[]);
    need_browser!();
    let dist = dist();
    let root = short_tmp("glb");
    let home = root.path().join("home");
    let _tmux = Tmux::new(&sock, &["boss"]);
    worker(&home, "boss", "idle", "Synthetic boss");
    worker(&home, "cad-worker", "idle", "Synthetic CAD worker");
    let (cad, pcb) = (glb::cad(), glb::pcb());
    let cad_path = root.path().join("robot-cad.glb");
    let pcb_path = root.path().join("board-pcb.glb");
    let png_path = root.path().join("schematic.png");
    std::fs::write(&cad_path, &cad).unwrap();
    std::fs::write(&pcb_path, &pcb).unwrap();
    std::fs::write(&png_path, b64(TINY_PNG)).unwrap();
    let paths = perch_core::paths::Paths::new(home.clone());
    let add = |title: &str, request: &str, files: &[&Path]| perch_core::reviews::add_review(&paths, title, request, "cad-worker", files).unwrap();
    let item = add("3D Hardware Review", "Check exploded CAD & 3D PCB orientation", &[&cad_path, &pcb_path, &png_path]);
    let srv = Server::start(&home, &dist, 0, config(&home));

    // The server side the viewer relies on.
    let (st, hs, body) = srv.get(&format!("/api/reviews/{}/0", item.id));
    assert_eq!(st, 200);
    assert_eq!(header(&hs, "content-type"), "model/gltf-binary");
    assert_eq!(body, cad);
    let s0 = stored(&home, &item.id, 0);
    std::fs::remove_file(&s0).unwrap();
    std::os::unix::fs::symlink(&cad_path, &s0).unwrap();
    assert_eq!(srv.get(&format!("/api/reviews/{}/0", item.id)).0, 404, "stored symlink GLB refused");
    std::fs::remove_file(&s0).unwrap();
    std::fs::write(&s0, &cad).unwrap();
    std::fs::set_permissions(&s0, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();

    let base = srv.url("");
    let base = base.trim_end_matches('/').to_string();
    for (suffix, width, height) in [("desktop", 1360u32, 900u32), ("phone", 390, 844)] {
        if width == 390 {
            add("3D Mobile Review", "Check phone touch CAD & PCB", &[&cad_path, &pcb_path]);
        }
        let cur = srv.state()["reviews"][0].clone();
        let cur_id = cur["id"].as_str().unwrap().to_string();
        let nfiles = cur["files"].as_array().unwrap().len();
        let b = Browser::new(&format!("glb-{suffix}"), &WEBGL_ARGS);
        b.open(&srv.url("/#/overview"));
        b.viewport(width, height);
        b.ab(&["reload"]);
        b.wait_sel(".review-card");
        let ready = |expr: &str| {
            if let Err(e) = b.try_ab(&["wait", "--timeout", "30000", "--fn", expr]) {
                let open = b.try_js("[...document.querySelectorAll('.review-file[open]')].map(f => f.textContent.slice(0, 400))");
                panic!("waiting for `{expr}`: {e}; open files: {open:?}\n{}", b.diag());
            }
        };
        let file = |n: usize| format!(".review-file:nth-child({n})");

        // A test-only WebGL lifecycle spy before any 3D file opens.
        b.js(&format!("window.__mvName = 'modelViewMatrix'; {GL_SPY}"));
        let pre: Vec<String> = serde_json::from_value(b.js("performance.getEntriesByType('resource').map(r => r.name)")).unwrap();
        assert!(!pre.iter().any(|n| n.contains("perch_viewer")), "3D viewer chunk stays unloaded until a GLB opens: {pre:?}");
        assert!(!pre.iter().any(|n| n.contains("/api/reviews/")), "no review GLB fetched before open");

        // Open the CAD GLB.
        b.click_el(&format!("{} summary", file(1)));
        ready(&format!("document.querySelector('{} .model-view')?.dataset.state === 'ready'", file(1)));
        assert_eq!(b.js("document.querySelector('.model-view').dataset.explodeMode"), json!("authored"));
        assert_eq!(b.js("document.querySelector('.model-view').dataset.parts"), json!("5"));
        assert_eq!(b.js("window.__xss ?? null"), Value::Null, "GLB labels/summary cannot execute HTML/JS");
        assert!(b.js_bool("document.querySelector('.model-summary').textContent.includes('<script>')"), "summary rendered as literal text");
        assert!(b.js_bool("document.querySelector('.model-canvas').getBoundingClientRect().width > 200"));
        assert_eq!(b.js("getComputedStyle(document.querySelector('.model-canvas')).touchAction"), json!("none"), "canvas prevents page scroll during touch orbit");
        assert!(
            b.js_bool("[...document.querySelectorAll('.review-card,.model-view')].every(el=>{const b=el.getBoundingClientRect();return b.left>=0 && b.right<=innerWidth+1;})"),
            "fits viewport width"
        );
        b.js("document.querySelector('.model-canvas').scrollIntoView({block:'center'}); true");
        ready("Array.isArray(window.__glSpy.modelView)");
        let mv = || b.js("JSON.stringify(window.__glSpy.modelView)").as_str().unwrap().to_string();
        if width == 390 {
            let before = mv();
            let xy = b.js("(()=>{const b=document.querySelector('.model-canvas').getBoundingClientRect();return [Math.round(b.left+b.width/2),Math.round(b.top+b.height/2)]})()");
            let (x, y) = (xy[0].as_f64().unwrap(), xy[1].as_f64().unwrap());
            let mut cdp = Cdp::page(&b.cdp_url());
            touch(&mut cdp, x, y, false);
            ready(&format!("JSON.stringify(window.__glSpy.modelView) !== {}", js_str(&before)));
            let orbit = mv();
            touch(&mut cdp, x, y, true);
            ready(&format!("JSON.stringify(window.__glSpy.modelView) !== {}", js_str(&orbit)));
            eprintln!("✓ {width}px: one-finger orbit and two-finger pinch move the camera");
        }

        // Explode slider, parts hide/isolate/show all, fullscreen.
        let before = mv();
        b.js("(() => { const r = document.querySelector('.model-explode input[type=range]'); r.value = '80'; r.dispatchEvent(new Event('input', { bubbles: true })); return true; })()");
        ready("document.querySelector('.model-view').dataset.explode === '80'");
        ready(&format!("JSON.stringify(window.__glSpy.modelView) !== {}", js_str(&before)));
        b.click_el(".model-actions button:nth-child(1)"); // Parts
        ready("document.querySelectorAll('.model-part').length === 5");
        assert!(
            b.js_bool(
                "(() => { const box = document.querySelector('.model-parts-list').getBoundingClientRect();
                return [...document.querySelectorAll('.model-swatch,.model-part-name,.model-hide-btn')].every(el => { const r = el.getBoundingClientRect(); return r.left >= box.left - 1 && r.right <= box.right + 1; }); })()"
            ),
            "part swatches, labels and hide buttons stay inside parts list bounds"
        );
        assert!(b.js_bool("[...document.querySelectorAll('.model-label')].some(el => el.textContent.includes('<img src=x'))"), "part label rendered as literal text");
        b.click_el(".model-part:nth-child(3) .model-hide-btn"); // hide Top Shell
        ready("document.querySelector('.model-view').dataset.hidden === '1'");
        b.click_el(".model-part:nth-child(1) .model-part-name"); // isolate Front Tub
        ready("document.querySelector('.model-view').dataset.hidden === '4'");
        b.click_el(".model-parts-head .link"); // Show all
        ready("document.querySelector('.model-view').dataset.hidden === '0'");
        b.click_el(".model-actions button:last-child"); // Expand
        ready("document.querySelector('.model-view').dataset.fullscreen === '1'");
        b.click_el(".model-views button:nth-child(2)"); // Top
        b.click(".model-full-head button"); // Close
        ready("document.querySelector('.model-view').dataset.fullscreen === '0'");

        // A second open gets feedback controls, but no fetch or WebGL context.
        b.click_el(&format!("{} summary", file(2)));
        ready(&format!("document.querySelector('{} .model-overlay.err')?.textContent.includes('Only one')", file(2)));
        assert_eq!(b.js("window.__glSpy.created"), json!(1));
        assert_eq!(b.js(&format!("performance.getEntriesByType('resource').filter(r=>r.name.endsWith('/{cur_id}/1')).length")), json!(0));
        assert!(b.js_bool(&format!("!!document.querySelector('{} textarea')", file(2))));
        b.click_el(&format!("{} summary", file(2)));

        // Open/close cycles release every WebGL context (4 in total on the CAD file).
        let toggle = |n: usize| b.click_el(&format!("{} summary", file(n)));
        let closed = |n: usize| ready(&format!("!document.querySelector('{} canvas')", file(n)));
        let opened = |n: usize| ready(&format!("document.querySelector('{} .model-view')?.dataset.state === 'ready'", file(n)));
        for _ in 0..3 {
            toggle(1);
            closed(1);
            toggle(1);
            opened(1);
        }
        toggle(1);
        closed(1);
        let spy = b.js("window.__glSpy");
        assert_eq!(spy["created"], 4, "expected 4 WebGL contexts across 4 open/close cycles");
        assert_eq!(spy["lost"], 4, "every closed WebGL context must be explicitly released");

        // A failed first draw disposes the context, canvas and observers and frees the slot.
        b.js("window.__failDraw = true");
        toggle(1);
        ready(&format!("document.querySelector('{} .model-overlay.err')?.textContent.includes('simulated first-draw error')", file(1)));
        assert_eq!(b.js("[window.__glSpy.created,window.__glSpy.lost,document.querySelectorAll('canvas.model-canvas').length]"), json!([5, 5, 0]));
        toggle(1);

        // Close during a pending body read: the read is aborted and no late context appears.
        b.js(&format!(
            "(() => {{
                const fetchOrig = window.fetch;
                const target = '/api/reviews/{cur_id}/0';
                window.fetch = (input, init) => {{
                    if (input !== target) return fetchOrig(input, init);
                    window.__readStarted = false;
                    return Promise.resolve(new Response(new ReadableStream({{
                        start(c) {{
                            window.__readStarted = true;
                            init.signal.addEventListener('abort', () => {{ window.__readAborted = true; c.error(init.signal.reason); }}, {{ once: true }});
                        }}
                    }})));
                }};
                window.__unhold = () => {{ window.fetch = fetchOrig; }};
                return true;
            }})()"
        ));
        toggle(1);
        ready("window.__readStarted === true");
        toggle(1);
        ready("window.__readAborted === true");
        b.js("window.__unhold(); true");
        assert_eq!(b.js("window.__glSpy.created"), json!(5));

        // The PCB GLB (meter scale, +Y up); an idle viewer stops drawing; context loss cleans up.
        toggle(2);
        opened(2);
        b.click_el(&format!("{} .model-views button:nth-child(3)", file(2))); // Bottom
        // Wait for the single triggered render to settle (up to 5s under heavy SwiftShader load),
        // then confirm draws stays constant across a 300ms quiet window.
        let idle_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut prev_draws = b.js("window.__glSpy.draws");
        loop {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let cur_draws = b.js("window.__glSpy.draws");
            if cur_draws == prev_draws {
                break;
            }
            assert!(
                std::time::Instant::now() < idle_deadline,
                "idle viewer must not keep rendering (draws kept advancing: {prev_draws} -> {cur_draws})"
            );
            prev_draws = cur_draws;
        }
        b.js("window.__latestGL.getExtension('WEBGL_lose_context').loseContext(); true");
        ready(&format!("document.querySelector('{} .model-overlay.err')?.textContent.includes('context was lost')", file(2)));
        assert_eq!(b.js("[window.__glSpy.created,window.__glSpy.lost,document.querySelectorAll('canvas.model-canvas').length]"), json!([6, 6, 0]));

        // No request leaves the origin.
        let urls: Vec<String> = serde_json::from_value(b.js("performance.getEntriesByType('resource').map(r => r.name)")).unwrap();
        let foreign: Vec<_> = urls.iter().filter(|u| !u.starts_with(&format!("{base}/"))).collect();
        assert!(foreign.is_empty(), "unexpected external resource request: {foreign:?}");
        assert!(urls.iter().any(|n| n.contains("perch_viewer")), "the viewer chunk did load");

        // Feedback on the CAD file (Enter on desktop, tap on phone); the PCB sibling stays live.
        toggle(1);
        ready(&format!("!!document.querySelector('{} textarea')", file(1)));
        let cad_sel = format!("{} textarea", file(1));
        let note = format!("Explode looks clean at {width}px.");
        b.ab(&["fill", &cad_sel, &note]);
        b.ab(&["focus", &cad_sel]);
        b.ab(&["press", "End"]);
        b.ab(&["press", "Shift+Enter"]);
        assert_eq!(b.js(&format!("document.querySelector('{cad_sel}').value")), json!(format!("{note}\n")), "Shift+Enter adds a line");
        let full = format!("{note}\nMove wheel 2mm out.");
        b.ab(&["fill", &cad_sel, &full]);
        if width == 1360 {
            b.ab(&["press", "Enter"]);
        } else {
            b.js(&format!("document.querySelector('{} .review-tools').scrollIntoView({{block:'center'}}); true", file(1)));
            b.ab(&["tap", &format!("{} button[type=submit]", file(1))]);
        }
        ready(&format!("document.querySelectorAll('.review-file').length === {}", nfiles - 1));
        let wmsgs = inbox(&home, "cad-worker");
        let fb = wmsgs
            .iter()
            .find(|m| m["text"].as_str().is_some_and(|t| t.contains(&format!("comment (verbatim):\n{full}"))))
            .unwrap_or_else(|| panic!("cad-worker inbox received GLB review feedback: {wmsgs:?}"));
        let text = fb["text"].as_str().unwrap();
        assert!(text.contains("robot-cad.glb"), "direct feedback mentions filename: {text}");
        assert!(text.contains(&cur_id), "direct feedback mentions reviewId: {text}");
        assert!(!text.contains("review-feedback"), "direct feedback must not expose review-feedback host path: {text}");
        let attached = fb["files"].as_array().and_then(|a| a.first()).and_then(|v| v.as_str()).expect("worker-readable GLB file attachment");
        assert!(attached.ends_with(".glb"), "expected .glb file attachment, got {attached}");
        assert_eq!(std::fs::read(attached).unwrap(), cad);
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(attached).unwrap().permissions()) & 0o777, 0o600);
        let snap = home.join(format!("review-feedback/{cur_id}-0/media.glb"));
        assert_eq!(std::fs::read(&snap).unwrap(), cad);
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&snap).unwrap().permissions()) & 0o777, 0o600);
        let bmsgs = inbox(&home, "boss");
        assert!(
            bmsgs.iter().any(|m| {
                m["kind"] == "notice"
                    && m["text"].as_str().is_some_and(|t| t.contains("for cad-worker delivered directly:"))
            }),
            "boss inbox should receive passive FYI notice: {bmsgs:?}"
        );
        assert_eq!(srv.get(&format!("/api/reviews/{cur_id}/1")).0, 200, "sibling PCB stays live");
        assert_eq!(srv.get(&format!("/api/reviews/{cur_id}/0")).0, 404);

        // A stored file corrupted to invalid magic (same length): the client refuses it.
        if b.js_bool(&format!("document.querySelector('{}').open", file(1))) {
            toggle(1);
            closed(1);
        }
        std::fs::write(stored(&home, &cur_id, 1), vec![0x58u8; pcb.len()]).unwrap();
        toggle(1);
        ready(&format!("document.querySelector('{} .model-view')?.dataset.state === 'error'", file(1)));
        assert!(b.js_bool("document.querySelector('.model-overlay.err')?.textContent.includes('Not a valid GLB')"));

        // Mark the rest reviewed; the card goes away.
        loop {
            let remaining = b.js("document.querySelectorAll('.review-file').length").as_u64().unwrap();
            if remaining == 0 {
                break;
            }
            if !b.js_bool("document.querySelector('.review-file').open") {
                b.click_el(".review-file summary");
            }
            ready("!!document.querySelector('.review-file .review-mark')");
            b.click_el(".review-file .review-mark");
            ready(&format!("document.querySelectorAll('.review-file').length < {remaining}"));
        }
        ready("!document.querySelector('.review-card')");
        assert!(b.page_errors().is_empty(), "page errors: {:?}", b.page_errors());
        eprintln!(
            "✓ {width}px Chromium: lazy load, explode/hide/isolate/fullscreen, one viewer, close during read, first-draw failure and context-loss cleanup, idle rendering, PCB, feedback, corrupt GLB"
        );

        // Real exporter output: the lane's CAD fixture (or PERCH_REAL_CAD_GLB / PERCH_REAL_PCB_GLB,
        // as in TS), copied into the test dir.
        for (i, (kind, src)) in glb::real().into_iter().enumerate() {
            let p = root.path().join(format!("real-{i}.glb"));
            std::fs::copy(&src, &p).unwrap();
            add(&format!("Representative fixture {i}"), "Verify a real native exporter", &[&p]);
            ready("!!document.querySelector('.review-file summary')");
            b.click_el(".review-file summary");
            ready("document.querySelector('.model-view')?.dataset.state === 'ready'");
            b.click_el(if i == 0 { ".model-views button:nth-child(2)" } else { ".model-views button:nth-child(3)" });
            let parts = b.js("document.querySelector('.model-view').dataset.parts");
            b.click_el(".review-file .review-mark");
            ready("!document.querySelector('.review-card')");
            assert!(b.page_errors().is_empty(), "page errors: {:?}", b.page_errors());
            eprintln!("✓ {width}px representative {kind} exporter {} ({parts} parts)", src.display());
        }
    }
}

/// New (no TS counterpart): open and close the 3D review 20 times. Every WebGL context is
/// released (created == lost, no canvas left), and the JS heap after a forced GC
/// (`--js-flags=--expose-gc`, precise `performance.memory`) grows by less than 4 MB from the
/// state after the first cycle (which pays the one-time viewer module load).
#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn glb_viewer_does_not_leak() {
    const CYCLES: usize = 20;
    const HEAP_BOUND: f64 = 4.0 * 1024.0 * 1024.0;
    // No tmux here: the socket is per process and glb_review_in_chromium owns its server.
    isolate(&[]);
    need_browser!();
    let dist = dist();
    let root = short_tmp("glbleak");
    let home = root.path().join("home");
    let model = root.path().join("model.glb");
    match glb::real().into_iter().next() {
        Some((_, src)) => std::fs::copy(&src, &model).map(|_| ()).unwrap(),
        None => std::fs::write(&model, glb::cad()).unwrap(),
    }
    let paths = perch_core::paths::Paths::new(home.clone());
    perch_core::reviews::add_review(&paths, "Leak check", "Open and close many times", "boss", &[&model]).unwrap();
    let srv = Server::start(&home, &dist, 0, config(&home));
    let mut args = WEBGL_ARGS.to_vec();
    args.extend(["--js-flags=--expose-gc", "--enable-precise-memory-info"]);
    let b = Browser::new("glbleak", &args);
    b.open(&srv.url("/#/overview"));
    b.viewport(1360, 900);
    b.wait_sel(".review-card");
    b.js(&format!("window.__mvName = 'modelViewMatrix'; {GL_SPY}"));
    let heap = || b.js("(async () => { for (let i = 0; i < 3; i++) { gc(); await new Promise(r => setTimeout(r, 50)); } return performance.memory.usedJSHeapSize; })()").as_f64().unwrap();
    let mut base = 0.0;
    for i in 0..CYCLES {
        b.click_el(".review-file summary");
        b.wait_ms("document.querySelector('.review-file .model-view')?.dataset.state === 'ready'", 30_000);
        b.wait("(window.__glSpy.draws || 0) > 0");
        b.click_el(".review-file summary");
        b.wait("!document.querySelector('.review-file canvas')");
        if i == 0 {
            base = heap();
        }
    }
    let spy = b.js("[window.__glSpy.created, window.__glSpy.lost, document.querySelectorAll('canvas').length]");
    assert_eq!(spy, json!([CYCLES, CYCLES, 0]), "[created, lost, canvases] after {CYCLES} cycles");
    let end = heap();
    let growth = end - base;
    assert!(growth < HEAP_BOUND, "JS heap grew {growth} bytes over {} cycles (bound {HEAP_BOUND})", CYCLES - 1);
    assert!(b.page_errors().is_empty(), "page errors: {:?}", b.page_errors());
    eprintln!("✓ {CYCLES} open/close cycles: {CYCLES} contexts created and released, heap {base:.0} -> {end:.0} bytes ({:+.0} kB)", growth / 1024.0);
}

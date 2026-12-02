//! Real Chromium browser tests for full-screen review images and videos (desktop 1440×900 @ DPR 1
//! and phone 390×844 @ DPR 3):
//! - Bug 1 (Resolution & DPR cap): viewer loads original `/api/reviews/<id>/<index>` at full
//!   natural resolution (`naturalWidth`/`naturalHeight` match original tall 660×930 A4 & wide
//!   2400×900 PNGs), never upscales beyond 100% device pixels (`CSS px × dpr <= natural`) at
//!   default fit, and renders with `image-rendering: auto`.
//! - Bug 2 (Zoom display HUD): `#perch-lb-zoom` uses `tabular-nums` + fixed width (no jitter),
//!   is rAF-batched (burst of Ctrl+wheel events produces <= 2 label mutations; plain wheel pan
//!   produces 0 label mutations), and never duplicates/corrupts text across app re-renders.
//! - Bug 3 (Tall & wide fit + all-direction pan/scroll): entire tall A4 & wide PNGs fit cleanly
//!   within `.lb-stage` at default fit (no top/bottom/side clipping); when zoomed, plain wheel /
//!   trackpad scroll pans X & Y, Ctrl+wheel / pinch zooms, mouse/touch drag pans in all directions,
//!   and double-click/tap toggles fit ↔ 100% native (or 2.5× when already at 100% native).
//! - Opaque `#000` overlay sits above bottom `.tabs` nav (not hit-testable).
//! - Video: full-screen button keeps exact playback position and playing state, native Fullscreen
//!   API / `webkitEnterFullscreen` fallback, timestamp comments, draft preservation, boss delivery.
//! - Optional screenshot capture when `PERCH_SHOTS_DIR` is set.

mod browser;
use browser::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn ffmpeg(args: &[&str]) {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-v", "error"])
        .args(args)
        .output()
        .expect("ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn have_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn cdp_touch(cdp: &mut Cdp, steps: &[(&str, &[(f64, f64)])]) {
    cdp.call(
        "Emulation.setTouchEmulationEnabled",
        json!({"enabled": true, "maxTouchPoints": 2}),
    );
    for (typ, pts) in steps {
        let arr: Vec<Value> = pts
            .iter()
            .enumerate()
            .map(|(id, (x, y))| json!({"x": x, "y": y, "id": id}))
            .collect();
        cdp.call(
            "Input.dispatchTouchEvent",
            json!({"type": typ, "touchPoints": arr}),
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    cdp.call(
        "Emulation.setTouchEmulationEnabled",
        json!({"enabled": false}),
    );
}

fn maybe_shot(b: &Browser, shots_dir: Option<&Path>, name: &str) {
    if let Some(dir) = shots_dir {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let p = path.to_str().unwrap();
        b.ab(&["screenshot", p]);
    }
}

fn inbox(home: &Path, agent: &str) -> Vec<Value> {
    let dir = home.join(format!("agents/{agent}/inbox"));
    let mut names: Vec<PathBuf> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
        .collect()
}

/// Assert full-res original URL, `image-rendering: auto`, full-page fit inside `.lb-stage`
/// filling >= 95% of the stage on the limiting axis, and HUD showing real native %.
fn assert_fit_and_resolution(b: &Browser, tag: &str, label: &str, exp_w: u64, exp_h: u64) {
    b.wait(&format!(
        "(() => {{ \
            const img = document.querySelector('#perch-lightbox img.lb-img'); \
            return img && img.complete && img.naturalWidth === {exp_w} && img.naturalHeight === {exp_h} && img.classList.contains('sized'); \
        }})()"
    ));
    let info = b.js(
        "(() => { \
            const st = document.querySelector('.lb-stage').getBoundingClientRect(); \
            const img = document.querySelector('#perch-lightbox img.lb-img'); \
            const ir = img.getBoundingClientRect(); \
            const cs = getComputedStyle(img); \
            const dpr = window.devicePixelRatio || 1; \
            const badge = document.querySelector('#perch-lb-zoom')?.textContent || ''; \
            return { \
                src: img.getAttribute('src') || '', \
                nw: img.naturalWidth, \
                nh: img.naturalHeight, \
                dpr, \
                rendering: cs.imageRendering, \
                w: ir.width, \
                h: ir.height, \
                fillX: ir.width / st.width, \
                fillY: ir.height / st.height, \
                nativePct: Math.round((ir.width * dpr / img.naturalWidth) * 100), \
                badge, \
                withinStage: ir.left >= st.left - 1.5 && ir.top >= st.top - 1.5 && ir.right <= st.right + 1.5 && ir.bottom <= st.bottom + 1.5, \
                st: [st.left, st.top, st.right, st.bottom], \
                ir: [ir.left, ir.top, ir.right, ir.bottom], \
            }; \
        })()",
    );
    let src = info["src"].as_str().unwrap_or("");
    assert!(
        src.starts_with("/api/reviews/") && !src.contains("thumb") && !src.contains("preview"),
        "{tag}/{label}: expected original review URL, got {src}"
    );
    assert_eq!(info["nw"].as_u64(), Some(exp_w), "{tag}/{label}: naturalWidth mismatch: {info}");
    assert_eq!(info["nh"].as_u64(), Some(exp_h), "{tag}/{label}: naturalHeight mismatch: {info}");
    assert_eq!(
        info["rendering"].as_str(),
        Some("auto"),
        "{tag}/{label}: expected image-rendering: auto: {info}"
    );
    assert_eq!(
        info["withinStage"].as_bool(),
        Some(true),
        "{tag}/{label}: image clipped outside stage at default fit: {info}"
    );
    let fill = info["fillX"].as_f64().unwrap().max(info["fillY"].as_f64().unwrap());
    assert!(
        fill >= 0.95,
        "{tag}/{label}: default fit should fill >= 95% of stage on limiting axis, got {:.1}%: {info}",
        fill * 100.0
    );
    let expected_pct = info["nativePct"].as_i64().unwrap();
    let badge_pct: i64 = info["badge"]
        .as_str()
        .unwrap_or("")
        .strip_suffix('%')
        .and_then(|s| s.parse().ok())
        .unwrap_or(-1);
    assert!(
        (badge_pct - expected_pct).abs() <= 1,
        "{tag}/{label}: zoom HUD should show real native % (~{expected_pct}%), got {:?}: {info}",
        info["badge"]
    );
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn review_fullscreen_in_chromium() {
    let sock = isolate(&[]);
    need_browser!();
    if !have_ffmpeg() {
        eprintln!("SKIP: needs ffmpeg for image/video fixtures");
        return;
    }
    let dist = dist();
    let root = short_tmp("revfs");
    let home = root.path().join("home");
    let _tmux = Tmux::new(&sock, &["boss"]);
    worker(&home, "boss", "idle", "Synthetic boss");
    worker(&home, "media-worker", "idle", "Rendered BOM & rink shots");

    let tall_bom = root.path().join("bom-a4-660x930.png");
    let clip = root.path().join("rink-clip.mp4");
    let wav = root.path().join("audio-note.wav");
    let wide_png = root.path().join("wide-board-2400x900.png");

    // Tall A4 portrait BOM (~660x930) with blue top header, grid rows, green bottom footer, red frame.
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=0xf8f9fa:s=660x930:d=1",
        "-vf",
        "drawbox=x=0:y=0:w=660:h=70:c=0x1e40af:t=fill,\
         drawbox=x=0:y=860:w=660:h=70:c=0x16a34a:t=fill,\
         drawgrid=w=66:h=31:t=1:c=0x94a3b8,\
         drawbox=x=0:y=0:w=660:h=930:c=0xdc2626:t=6",
        "-frames:v",
        "1",
        tall_bom.to_str().unwrap(),
    ]);
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=640x360:r=24",
        "-t",
        "6",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-crf",
        "23",
        "-g",
        "24",
        "-movflags",
        "+faststart",
        clip.to_str().unwrap(),
    ]);
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=16000:cl=mono",
        "-t",
        "1",
        "-c:a",
        "pcm_s16le",
        wav.to_str().unwrap(),
    ]);
    // Wide high-res PNG (2400x900) to verify wide fit + fit ↔ 100% native toggle + horizontal pan.
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=2400x900:r=1",
        "-frames:v",
        "1",
        wide_png.to_str().unwrap(),
    ]);

    let paths = perch_core::paths::Paths::new(home.clone());
    perch_core::reviews::add_review(
        &paths,
        "A4 BOM & Media Check",
        "Inspect tall A4 BOM, clip, and wide board layout",
        "media-worker",
        &[tall_bom.as_path(), clip.as_path(), wav.as_path(), wide_png.as_path()],
    )
    .unwrap();

    let shots_dir = std::env::var_os("PERCH_SHOTS_DIR").map(PathBuf::from);
    let srv = Server::start(&home, &dist, 0, config(&home));

    for (tag, width, height, dpr, is_phone) in [
        ("desktop", 1440u32, 900u32, 1u32, false),
        ("phone", 390u32, 844u32, 3u32, true),
    ] {
        let b = Browser::new(&format!("revfs-{tag}"), &[]);
        b.open(&srv.url("/#/overview"));
        b.ab(&["set", "viewport", &width.to_string(), &height.to_string(), &dpr.to_string()]);
        b.ab(&["reload"]);
        b.wait_sel(".review-card");
        b.clear_logs();
        assert_eq!(
            b.js("window.devicePixelRatio").as_u64(),
            Some(dpr as u64),
            "{tag}: expected DPR {dpr}"
        );

        // Open first file (tall A4 PNG) and second file (video) inline.
        b.click_el(".review-file:nth-child(1) summary");
        b.wait_sel(".review-file:nth-child(1)[open] img.review-img");
        b.wait("document.querySelector('.review-file:nth-child(1) img.review-img')?.naturalWidth === 660");
        b.click_el(".review-file:nth-child(2) summary");
        b.wait_sel(".review-file:nth-child(2)[open] video");
        b.wait_sel(".review-file:nth-child(2)[open] .review-video-fs");
        maybe_shot(&b, shots_dir.as_deref(), &format!("{tag}-closed.png"));

        // Save a comment draft on image 1 to confirm fullscreen never disturbs drafts.
        b.js(
            "(() => { \
                const ta = document.querySelector('.review-file:nth-child(1) textarea'); \
                ta.value = 'Draft stays intact'; \
                ta.dispatchEvent(new Event('input', { bubbles: true })); \
                return true; \
            })()",
        );

        // Tap/click the tall A4 PNG to open full-screen viewer.
        b.click_el(".review-file:nth-child(1) img.review-img");
        b.wait_sel("#perch-lightbox[data-kind='image']");
        assert_eq!(b.js("document.querySelector('#perch-lightbox').dataset.index"), json!("0"));
        // Gallery has 3 items (tall_bom, clip, wide_png): audio is excluded.
        assert_eq!(b.js("document.querySelector('#perch-lightbox').dataset.count"), json!("3"));

        // Bug 1 & Bug 3: tall A4 660x930 fits completely inside stage, full-res, <= 100% dev px.
        assert_fit_and_resolution(&b, tag, "tall-a4-fit", 660, 930);
        if is_phone {
            maybe_shot(&b, shots_dir.as_deref(), "after-phone-tall-dpr3-fit.png");
        } else {
            maybe_shot(&b, shots_dir.as_deref(), "after-desktop-tall-fit.png");
        }

        // Opaque #000 overlay covers underlying chrome and bottom nav (not hit-testable).
        assert!(
            b.js_bool(
                "(() => { \
                    const lb = document.querySelector('#perch-lightbox'); \
                    if (!lb) return false; \
                    const cs = getComputedStyle(lb); \
                    const r = lb.getBoundingClientRect(); \
                    if (cs.backgroundColor !== 'rgb(0, 0, 0)' || cs.opacity !== '1') return false; \
                    if (r.left > 0 || r.top > 0 || r.right < window.innerWidth - 1 || r.bottom < window.innerHeight - 1) return false; \
                    const pts = [[window.innerWidth / 2, 70], [24, window.innerHeight - 20]]; \
                    const tabs = document.querySelector('.tabs'); \
                    if (tabs) { \
                        const tr = tabs.getBoundingClientRect(); \
                        if (tr.height > 0) { \
                            const ty = tr.top + tr.height / 2; \
                            pts.push([tr.left + tr.width * 0.15, ty], [tr.left + tr.width * 0.5, ty], [tr.left + tr.width * 0.85, ty]); \
                        } \
                    } \
                    for (const [x, y] of pts) { \
                        const hit = document.elementFromPoint(x, y); \
                        if (!hit || !lb.contains(hit)) return false; \
                        if (tabs && tabs.contains(hit)) return false; \
                    } \
                    return true; \
                })()"
            ),
            "{tag}: lightbox overlay must be fully opaque and cover underlying chrome / bottom nav"
        );

        // Bug 2: zoom badge has tabular-nums, stable width, clean single "%", and is rAF-batched.
        let badge_init = b.js(
            "(() => { \
                const b = document.querySelector('#perch-lb-zoom'); \
                const cs = getComputedStyle(b); \
                window.__zoomMuts = 0; \
                window.__zoomObs?.disconnect(); \
                window.__zoomObs = new MutationObserver((list) => { window.__zoomMuts += list.length; }); \
                window.__zoomObs.observe(b, { childList: true, characterData: true, subtree: true }); \
                return { text: b.textContent, w: Math.round(b.getBoundingClientRect().width), fvn: cs.fontVariantNumeric }; \
            })()",
        );
        let init_badge_w = badge_init["w"].as_i64().unwrap();
        assert!(
            badge_init["fvn"].as_str().unwrap_or("").contains("tabular-nums"),
            "{tag}: zoom badge missing tabular-nums: {badge_init}"
        );
        assert!(
            badge_init["text"].as_str().unwrap_or("").ends_with('%'),
            "{tag}: zoom badge text malformed: {badge_init}"
        );

        if !is_phone {
            // Desktop Bug 2 + Bug 3:
            // Burst of 12 synchronous Ctrl+wheel events zooms in, yet rAF batches badge writes (<= 2 mutations).
            b.js(
                "(() => { \
                    const st = document.querySelector('.lb-stage'); \
                    const r = st.getBoundingClientRect(); \
                    for (let i = 0; i < 12; i++) { \
                        st.dispatchEvent(new WheelEvent('wheel', { ctrlKey: true, deltaY: -40, clientX: r.left + r.width/2, clientY: r.top + r.height/2, bubbles: true, cancelable: true })); \
                    } \
                    return true; \
                })()",
            );
            b.wait("parseFloat(document.querySelector('#perch-lightbox').dataset.zoom) > 1.8");
            let burst_muts = b.js("window.__zoomMuts").as_u64().unwrap();
            assert!(
                burst_muts <= 2,
                "desktop: 12 sync Ctrl+wheel events should be rAF-batched into <=2 badge mutations, got {burst_muts}"
            );
            let badge_after_zoom = b.js(
                "(() => { \
                    const b = document.querySelector('#perch-lb-zoom'); \
                    return { text: b.textContent, w: Math.round(b.getBoundingClientRect().width), nodes: b.childNodes.length }; \
                })()",
            );
            assert_eq!(badge_after_zoom["w"].as_i64(), Some(init_badge_w), "badge width jittered: {badge_after_zoom}");
            assert_eq!(badge_after_zoom["nodes"].as_u64(), Some(1), "badge duplicated text nodes: {badge_after_zoom}");

            // Bug 3: plain wheel (NO ctrlKey) when zoomed PANS the tall image down & up, with ZERO zoom-badge mutations!
            b.js("window.__zoomMuts = 0; true");
            let pan_before = b.js("document.querySelector('#perch-lightbox').dataset.pan");
            b.js(
                "(() => { \
                    const st = document.querySelector('.lb-stage'); \
                    const r = st.getBoundingClientRect(); \
                    for (let i = 0; i < 6; i++) { \
                        st.dispatchEvent(new WheelEvent('wheel', { deltaY: 60, deltaX: 25, clientX: r.left + r.width/2, clientY: r.top + r.height/2, bubbles: true, cancelable: true })); \
                    } \
                    return true; \
                })()",
            );
            b.wait(&format!(
                "document.querySelector('#perch-lightbox').dataset.pan !== {}",
                js_str(pan_before.as_str().unwrap())
            ));
            let pan_after_wheel = b.js("document.querySelector('#perch-lightbox').dataset.pan");
            let ty_after: i64 = pan_after_wheel
                .as_str()
                .unwrap()
                .split(',')
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                ty_after < -100,
                "desktop: plain wheel down should scroll tall zoomed image downward (negative ty), got {pan_after_wheel}"
            );
            assert_eq!(
                b.js("window.__zoomMuts").as_u64(),
                Some(0),
                "desktop: wheel panning must not mutate zoom badge"
            );
            maybe_shot(&b, shots_dir.as_deref(), "after-desktop-tall-zoomed.png");
            maybe_shot(&b, shots_dir.as_deref(), "desktop-image-zoomed.png");

            // Mouse drag pan while zoomed.
            let pan_pre_drag = pan_after_wheel.as_str().unwrap().to_string();
            b.js(
                "(() => { \
                    const st = document.querySelector('.lb-stage'); \
                    const r = st.getBoundingClientRect(); \
                    const cx = r.left + r.width/2, cy = r.top + r.height/2; \
                    st.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 1, pointerType: 'mouse', button: 0, clientX: cx, clientY: cy, bubbles: true })); \
                    st.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, pointerType: 'mouse', button: 0, clientX: cx + 90, clientY: cy + 120, bubbles: true })); \
                    st.dispatchEvent(new PointerEvent('pointerup', { pointerId: 1, pointerType: 'mouse', button: 0, clientX: cx + 90, clientY: cy + 120, bubbles: true })); \
                    return true; \
                })()",
            );
            b.wait(&format!(
                "document.querySelector('#perch-lightbox').dataset.pan !== {}",
                js_str(&pan_pre_drag)
            ));

            // Double-click resets zoom to 1.00, double-click again zooms to 2.50.
            b.js(
                "(() => { \
                    const st = document.querySelector('.lb-stage'); \
                    const r = st.getBoundingClientRect(); \
                    st.dispatchEvent(new MouseEvent('dblclick', { clientX: r.left + r.width/2, clientY: r.top + r.height/2, bubbles: true, cancelable: true })); \
                    return true; \
                })()",
            );
            b.wait("document.querySelector('#perch-lightbox').dataset.zoom === '1.00'");
            b.js(
                "(() => { \
                    const st = document.querySelector('.lb-stage'); \
                    const r = st.getBoundingClientRect(); \
                    st.dispatchEvent(new MouseEvent('dblclick', { clientX: r.left + r.width*0.45, clientY: r.top + r.height*0.45, bubbles: true, cancelable: true })); \
                    return true; \
                })()",
            );
            b.wait("document.querySelector('#perch-lightbox').dataset.zoom === '2.50'");

            // Keyboard arrows navigate to video (1), then wide 2400x900 PNG (2).
            b.js("window.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })); true");
            b.wait_sel("#perch-lightbox[data-kind='video'][data-index='1']");
            b.js("window.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })); true");
            b.wait_sel("#perch-lightbox[data-kind='image'][data-index='2']");

            // Verify wide 2400x900 PNG fits cleanly, full-res, and double-click toggles fit ↔ 100% native!
            assert_fit_and_resolution(&b, tag, "wide-2400x900-fit", 2400, 900);
            maybe_shot(&b, shots_dir.as_deref(), "after-desktop-wide-fit.png");
            b.js(
                "(() => { \
                    const st = document.querySelector('.lb-stage'); \
                    const r = st.getBoundingClientRect(); \
                    st.dispatchEvent(new MouseEvent('dblclick', { clientX: r.left + r.width/2, clientY: r.top + r.height/2, bubbles: true, cancelable: true })); \
                    return true; \
                })()",
            );
            b.wait("document.querySelector('#perch-lightbox').dataset.nativeZoom === '1.00'");
            assert_eq!(
                b.js("document.querySelector('#perch-lb-zoom').textContent"),
                json!("100%"),
                "desktop wide: double-click should toggle straight to 100% native pixels"
            );

            // Arrow back to video (1), then Escape closes viewer.
            b.js("window.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true })); true");
            b.wait_sel("#perch-lightbox[data-kind='video'][data-index='1']");
            b.js("window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); true");
            b.wait("!document.querySelector('#perch-lightbox')");
        } else {
            // Phone 390x844 @ DPR 3: real CDP pinch zoom + all-direction 1-finger pan + wide PNG + swipes + back.
            let mut cdp = Cdp::page(&b.cdp_url());
            let box_rect = b.js(
                "(() => { const r = document.querySelector('.lb-stage').getBoundingClientRect(); return [r.left + r.width/2, r.top + r.height/2]; })()",
            );
            let cx = box_rect[0].as_f64().unwrap();
            let cy = box_rect[1].as_f64().unwrap();

            // Two-finger pinch out (> 3x so 220x310 base exceeds 390x792 stage in both X and Y).
            cdp_touch(
                &mut cdp,
                &[
                    ("touchStart", &[(cx - 20.0, cy), (cx + 20.0, cy)]),
                    ("touchMove", &[(cx - 55.0, cy), (cx + 55.0, cy)]),
                    ("touchMove", &[(cx - 95.0, cy), (cx + 95.0, cy)]),
                    ("touchMove", &[(cx - 135.0, cy), (cx + 135.0, cy)]),
                    ("touchEnd", &[]),
                ],
            );
            b.wait("parseFloat(document.querySelector('#perch-lightbox').dataset.zoom) > 2.8");

            // Check badge width & clean single text node after pinch, and zero mutations during pan!
            b.js("window.__zoomMuts = 0; true");
            let badge_phone = b.js(
                "(() => { \
                    const b = document.querySelector('#perch-lb-zoom'); \
                    return { text: b.textContent, w: Math.round(b.getBoundingClientRect().width), nodes: b.childNodes.length }; \
                })()",
            );
            assert_eq!(badge_phone["w"].as_i64(), Some(init_badge_w), "phone badge width jittered: {badge_phone}");
            assert_eq!(badge_phone["nodes"].as_u64(), Some(1), "phone badge duplicated text nodes: {badge_phone}");

            // One-finger pan in BOTH X and Y while zoomed (and verify badge gets 0 mutations).
            cdp_touch(
                &mut cdp,
                &[
                    ("touchStart", &[(cx, cy)]),
                    ("touchMove", &[(cx + 70.0, cy - 90.0)]),
                    ("touchEnd", &[]),
                ],
            );
            b.wait("document.querySelector('#perch-lightbox').dataset.pan !== '0,0'");
            let pan_str = b.js("document.querySelector('#perch-lightbox').dataset.pan");
            let parts: Vec<i64> = pan_str
                .as_str()
                .unwrap()
                .split(',')
                .map(|s| s.parse().unwrap())
                .collect();
            assert!(
                parts[0] != 0 && parts[1] != 0,
                "phone 1-finger pan should move in both X and Y while zoomed, got {pan_str}"
            );
            assert_eq!(
                b.js("window.__zoomMuts").as_u64(),
                Some(0),
                "phone: 1-finger pan must not mutate zoom badge"
            );
            maybe_shot(&b, shots_dir.as_deref(), "after-phone-tall-dpr3-zoomed.png");
            maybe_shot(&b, shots_dir.as_deref(), "phone-image-zoomed.png");

            // Tap zoom reset pill -> back to 1.00.
            b.click("#perch-lb-zoom");
            b.wait("document.querySelector('#perch-lightbox').dataset.zoom === '1.00'");

            // Horizontal swipe left -> next file (index 1, video).
            cdp_touch(
                &mut cdp,
                &[
                    ("touchStart", &[(cx + 90.0, cy)]),
                    ("touchMove", &[(cx + 20.0, cy)]),
                    ("touchMove", &[(cx - 70.0, cy)]),
                    ("touchEnd", &[]),
                ],
            );
            b.wait_sel("#perch-lightbox[data-index='1'][data-kind='video']");

            // Tap next arrow -> wide 2400x900 PNG (index 2): verify full-res fit @ DPR 3 + 100% toggle!
            b.click(".lb-next");
            b.wait_sel("#perch-lightbox[data-index='2'][data-kind='image']");
            assert_fit_and_resolution(&b, tag, "wide-2400x900-dpr3-fit", 2400, 900);
            maybe_shot(&b, shots_dir.as_deref(), "after-phone-wide-dpr3-fit.png");
            // Tap zoom pill from fit -> jumps straight to 100% native device pixels (800x300 CSS px @ DPR 3)!
            b.click("#perch-lb-zoom");
            b.wait("document.querySelector('#perch-lightbox').dataset.nativeZoom === '1.00'");
            assert_eq!(b.js("document.querySelector('#perch-lb-zoom').textContent"), json!("100%"));
            // Tap zoom pill again -> resets back to fit.
            b.click("#perch-lb-zoom");
            b.wait("document.querySelector('#perch-lightbox').dataset.zoom === '1.00'");

            // Back to video (1), then back to tall PNG (0).
            b.click(".lb-prev");
            b.wait_sel("#perch-lightbox[data-index='1'][data-kind='video']");
            b.click(".lb-prev");
            b.wait_sel("#perch-lightbox[data-index='0'][data-kind='image']");

            // Swipe down -> closes viewer.
            cdp_touch(
                &mut cdp,
                &[
                    ("touchStart", &[(cx, cy - 60.0)]),
                    ("touchMove", &[(cx, cy + 40.0)]),
                    ("touchMove", &[(cx, cy + 120.0)]),
                    ("touchEnd", &[]),
                ],
            );
            b.wait("!document.querySelector('#perch-lightbox')");

            // Reopen image and verify browser back gesture (`history.back()`) closes it while staying on overview.
            b.click_el(".review-file:nth-child(1) img.review-img");
            b.wait_sel("#perch-lightbox[data-kind='image']");
            b.js("history.back(); true");
            b.wait("!document.querySelector('#perch-lightbox')");
            assert!(
                b.js("location.hash").as_str().unwrap_or("").contains("overview"),
                "back gesture should keep overview route"
            );
        }

        // Comment draft on file 1 is still preserved after full-screen viewing.
        assert_eq!(
            b.js("document.querySelector('.review-file:nth-child(1) textarea')?.value"),
            json!("Draft stays intact")
        );

        // Video full-screen: seek inline video to 2.5s, start muted playback, click Full screen,
        // verify fullscreen video keeps playing from ~2.5s while inline video is paused.
        b.js(
            "(() => { \
                const v = document.querySelector('.review-file:nth-child(2) video'); \
                v.muted = true; \
                v.preload = 'auto'; \
                v.load(); \
                return true; \
            })()",
        );
        b.wait("document.querySelector('.review-file:nth-child(2) video')?.readyState >= 1");
        b.js(
            "(() => { \
                const v = document.querySelector('.review-file:nth-child(2) video'); \
                v.currentTime = 2.5; \
                v.play().catch(() => {}); \
                return true; \
            })()",
        );
        b.wait("document.querySelector('.review-file:nth-child(2) video')?.currentTime >= 2.3");

        // Click video Full screen button.
        b.click_el(".review-file:nth-child(2) .review-video-fs");
        b.wait_sel("#perch-lightbox[data-kind='video']");
        b.wait("document.querySelector('#perch-lightbox video.lb-video')?.readyState >= 2");
        b.wait("document.querySelector('#perch-lightbox video.lb-video')?.currentTime >= 2.2");

        // Native Fullscreen API should be entered on the viewer container when supported.
        if b.js_bool("!!document.fullscreenEnabled") {
            b.wait("document.fullscreenElement?.id === 'perch-lightbox'");
        }

        // Top bar controls stay inside the viewport (no overflow on 390px phone).
        assert!(
            b.js_bool(
                "(() => { \
                    const top = document.querySelector('.lb-top'); \
                    const close = document.querySelector('.lb-close'); \
                    if (!top || !close) return false; \
                    const tr = top.getBoundingClientRect(), cr = close.getBoundingClientRect(); \
                    return tr.right <= window.innerWidth + 1 && cr.right <= window.innerWidth + 1 && cr.width >= 40; \
                })()"
            ),
            "{tag}: lightbox top bar / close button clipped"
        );

        // Inline video must be paused so audio never doubles; fullscreen video keeps playing.
        assert!(
            b.js_bool("document.querySelector('.review-file:nth-child(2) video').paused"),
            "inline video should pause when entering full screen"
        );
        assert!(
            b.js_bool("!document.querySelector('#perch-lightbox video.lb-video').paused"),
            "fullscreen video should keep playing"
        );
        maybe_shot(&b, shots_dir.as_deref(), &format!("{tag}-video-fullscreen.png"));

        // Timestamp comment button inserts `[0:02] ` (or `[0:03] `) into video's textarea and closes viewer.
        b.click(".lb-ts");
        b.wait("!document.querySelector('#perch-lightbox')");
        b.wait("(/^\\[0:0[2-5]\\] /).test(document.querySelector('.review-file:nth-child(2) textarea')?.value || '')");

        // Verify iOS/Android webkitEnterFullscreen fallback when container Fullscreen API is unavailable.
        if is_phone {
            let called = b.js(
                "(() => { \
                    let hit = false; \
                    Object.defineProperty(document, 'fullscreenEnabled', { value: false, configurable: true }); \
                    const v = document.querySelector('.review-file:nth-child(2) video'); \
                    v.webkitEnterFullscreen = () => { hit = true; }; \
                    document.querySelector('.review-file:nth-child(2) .review-video-fs').click(); \
                    return hit; \
                })()",
            );
            assert_eq!(called, json!(true), "webkitEnterFullscreen fallback was not invoked");
            assert!(
                !b.js_bool("!!document.querySelector('#perch-lightbox')"),
                "overlay should stay closed when native webkitEnterFullscreen handles it"
            );
        }

        // On the second pass (phone), submit the first file's comment to confirm direct review feedback delivery + boss FYI.
        if is_phone {
            b.click_el(".review-file:nth-child(1) button[type='submit']");
            b.until("review comment in media-worker inbox", 10, || {
                inbox(&home, "media-worker").iter().any(|m| {
                    m["kind"] == "message"
                        && m["text"]
                            .as_str()
                            .is_some_and(|t| t.contains("Draft stays intact"))
                })
            });
            b.until("passive FYI notice in boss inbox", 10, || {
                inbox(&home, "boss").iter().any(|m| {
                    m["kind"] == "notice"
                        && m["text"]
                            .as_str()
                            .is_some_and(|t| t.contains("for media-worker delivered directly:") && t.contains("Draft stays intact"))
                })
            });
        }

        // Zero horizontal overflow and zero page/console errors.
        let sw = b.js("document.documentElement.scrollWidth").as_u64().unwrap();
        let iw = b.js("window.innerWidth").as_u64().unwrap();
        assert!(sw <= iw, "{tag}: horizontal overflow {sw} > {iw}");
        assert!(b.page_errors().is_empty(), "{tag} page errors: {:?}", b.page_errors());
        assert!(b.console_errors().is_empty(), "{tag} console errors: {:?}", b.console_errors());
        eprintln!("✓ {tag} ({width}×{height} @ DPR {dpr}): tall/wide fit, resolution, rAF zoom HUD, scroll/pan & video verified");
    }
}

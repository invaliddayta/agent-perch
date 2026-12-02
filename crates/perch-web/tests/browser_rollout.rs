//! Port of `test/glb-rollout.ts`: a deploy that changes the 3D viewer chunk's hash, then an exact
//! rollback, with one foreground tab that has an open review draft holding a real dictated take.
//! The TS test checked out three git commits (hardened tip, a commit that rotates the viewer hash,
//! and the pre-GLB commit); here the "deploys" are dists: the built dist (A) and a copy (B) whose
//! viewer chunk is rewritten under a new hash (with boot.js and index.html updated), served by the
//! real server restarted on the same port with a new version. The rollback is back to A.
//!
//! Per deploy: draft storage fails (sessionStorage write throws) while a fake-microphone take is
//! dictated into the review draft, so the text and take ID live only in memory; the replacement
//! server comes up (an SSE-delivered question proves it), the tab stays (SSE stale reload blocked:
//! visible on the upgrade, hidden on the rollback); the old viewer chunk is 404, so opening the GLB
//! offers "Reload and keep review drafts", which refuses ("storage is unavailable"), as do the
//! reload notice and hidden/visible changes; text-only storage (no take IDs) still blocks; typing
//! persists the draft with its take ID; unrelated unsent chat text blocks too ("other unsent
//! text"); once that is cleared, the reload goes through (manual retry on the upgrade, visibility
//! on the rollback) and the reloaded tab restores the exact draft. No file was sent or retired.

mod browser;
use browser::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const FAKE: &str = r#"
import json, sys
print(json.dumps({"ready": True, "loadMs": 1}), flush=True)
inp = sys.stdin.buffer
while True:
    line = inp.readline()
    if not line: break
    h = json.loads(line)
    data = inp.read(h["bytes"])
    print(json.dumps({"id": h["id"], "text": "%.1f s at %d" % (len(data) / 2 / h["rate"], h["rate"]), "ms": 5}), flush=True)
"#;

const NOTE: &str = ".review-file:nth-child(2) textarea";
const RELOAD: &str = "document.querySelector('.review-file .err button.link')";

fn viewer_chunk(dist: &Path) -> String {
    let mut v: Vec<String> = std::fs::read_dir(dist.join("assets"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("perch_viewer-") && n.ends_with(".js"))
        .collect();
    assert_eq!(v.len(), 1, "{v:?}");
    v.pop().unwrap()
}

/// Copy `a` to `b`, then give the viewer glue a new content hash (as a changed viewer build
/// would) and point boot.js and index.html at it. Changed files lose their `.gz` siblings.
fn rotate_viewer(a: &Path, b: &Path) {
    assert!(std::process::Command::new("cp").arg("-r").arg(a).arg(b).status().unwrap().success());
    let walk = std::process::Command::new("chmod").args(["-R", "u+w"]).arg(b).status().unwrap();
    assert!(walk.success());
    let assets = b.join("assets");
    let old = viewer_chunk(b);
    let mut js = std::fs::read_to_string(assets.join(&old)).unwrap();
    js.push_str("\n// rotated by tests/browser_rollout.rs\n");
    let new = format!("perch_viewer-{}.js", &sha(&js)[..12]);
    std::fs::write(assets.join(&new), &js).unwrap();
    for f in [old.clone(), format!("{old}.gz")] {
        let _ = std::fs::remove_file(assets.join(f));
    }
    let boot_old = std::fs::read_dir(&assets)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("boot-") && n.ends_with(".js"))
        .unwrap();
    let boot = std::fs::read_to_string(assets.join(&boot_old)).unwrap().replace(&old, &new);
    let boot_new = format!("boot-{}.js", &sha(&boot)[..12]);
    std::fs::write(assets.join(&boot_new), &boot).unwrap();
    for f in [boot_old.clone(), format!("{boot_old}.gz")] {
        let _ = std::fs::remove_file(assets.join(f));
    }
    let index = std::fs::read_to_string(b.join("index.html")).unwrap().replace(&boot_old, &boot_new);
    std::fs::write(b.join("index.html"), index).unwrap();
    let _ = std::fs::remove_file(b.join("index.html.gz"));
}

/// Content hash like build-web.sh's (`sha256sum`).
fn sha(s: &str) -> String {
    use std::io::Write;
    let mut c = std::process::Command::new("sha256sum").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
    String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()
}

struct Rollout {
    home: PathBuf,
    port: u16,
    stt: Vec<String>,
    srv: Option<Server>,
    b: Browser,
}

impl Rollout {
    fn start(&mut self, dist: &Path, version: &str, marker: Option<&str>) {
        if let Some(mut s) = self.srv.take() {
            s.stop();
        }
        // Written after stop(): it can only arrive from the replacement server.
        if let Some(m) = marker {
            write(&self.home.join("questions/rollout.json"), json!({"id": m, "ts": now_ms(), "question": m}).to_string());
        }
        let mut cfg = config(&self.home);
        cfg.version = Some(version.into());
        cfg.stt_cmd = self.stt.clone();
        let srv = Server::start(&self.home, dist, self.port, cfg);
        assert_eq!(srv.state()["version"], version);
        self.srv = Some(srv);
    }
    fn srv(&self) -> &Server {
        self.srv.as_ref().unwrap()
    }
    fn wait(&self, expr: &str) {
        if let Err(e) = self.b.try_ab(&["wait", "--timeout", "8000", "--fn", expr]) {
            let d = self.b.try_js("[...document.querySelectorAll('.review-file')].map(el=>[el.open,el.textContent.slice(0,250)])");
            panic!("{expr}: {e}; details={d:?}\n{}", self.b.diag());
        }
    }
    fn toggle(&self, n: usize) {
        self.b.js(&format!("document.querySelector('.review-file:nth-child({n}) summary').click(); true"));
    }
    fn no_reload(&self) {
        assert_eq!(self.b.js("!!window.__sameOldTab"), json!(true), "the tab did not reload");
    }
    fn visibility(&self, state: &str, dispatch: bool) {
        self.b.js(&format!(
            "Object.defineProperty(document, 'visibilityState', {{ configurable: true, value: '{state}' }});
            Object.defineProperty(document, 'hidden', {{ configurable: true, value: {} }});
            {} true",
            state == "hidden",
            if dispatch { "document.dispatchEvent(new Event('visibilitychange'));" } else { "" }
        ));
    }
    fn field_value(&self, v: &str) {
        self.wait(&format!("document.querySelector('{NOTE}')?.value === {}", js_str(v)));
    }

    /// `keepDraftAcross` of the TS test; returns the dictated take's ID.
    fn keep_draft_across(&mut self, dist: &Path, version: &str, old_chunk: &str, marker: &str, hidden_sse: bool) -> String {
        self.toggle(2);
        self.wait(&format!("!!document.querySelector('{NOTE}')"));
        let note = format!("Unpersisted text for {marker}");
        let key = self.b.js(&format!("document.querySelector('{NOTE}').id")).as_str().unwrap().to_string();
        let keyj = js_str(&key);
        self.b.js(&format!(
            "(() => {{
                const key = {keyj};
                sessionStorage.removeItem(key);
                const original = Storage.prototype.setItem;
                Storage.prototype.setItem = function(k, v) {{
                    if (this === sessionStorage && k === key) {{
                        window.__attemptedDraft = JSON.parse(v);
                        throw new DOMException('Test-only write failure', 'QuotaExceededError');
                    }}
                    return original.call(this, k, v);
                }};
                window.__restoreDraftWrites = () => {{ Storage.prototype.setItem = original; }};
                window.__sameOldTab = true;
                return true;
            }})()"
        ));
        self.b.ab(&["fill", NOTE, &note]);
        let mic = ".review-file:nth-child(2) .micbtn";
        self.b.js(&format!("document.querySelector('{mic}').click(); true"));
        self.wait(&format!("document.querySelector('{mic}')?.getAttribute('aria-label') === 'Stop dictation'"));
        std::thread::sleep(std::time::Duration::from_millis(1100));
        self.b.js(&format!("document.querySelector('{mic}').click(); true"));
        self.wait("window.__attemptedDraft?.takeIds.length === 1");
        let draft = self.b.js("window.__attemptedDraft");
        let text = draft["text"].as_str().unwrap().to_string();
        let take = draft["takeIds"][0].as_str().unwrap().to_string();
        assert!(text.starts_with(&format!("{note} ")), "{draft}");
        assert!(regex::Regex::new(r"\d+\.\d s at 16000$").unwrap().is_match(&text), "{draft}");
        let corpus = std::fs::read_to_string(self.home.join("perch-dictation/index.jsonl")).unwrap();
        assert!(
            corpus.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).any(|t| t["type"] == "take" && t["id"] == take.as_str()),
            "the unpersisted take ID came from real local dictation, not a storage seed"
        );
        assert_eq!(self.b.js(&format!("sessionStorage.getItem({keyj})")), Value::Null);
        self.toggle(2);
        self.wait(&format!("!document.querySelector('{NOTE}')"));
        if hidden_sse {
            self.visibility("hidden", false);
        }

        self.start(dist, version, Some(marker));
        self.wait(&format!("document.querySelector('.qcard')?.textContent.includes({})", js_str(marker)));
        self.no_reload();
        assert_eq!(self.srv().get(&format!("/assets/{old_chunk}")).0, 404, "old viewer chunk is gone");
        self.toggle(1);
        self.wait(&format!("!!{RELOAD}"));
        self.b.js(&format!("{RELOAD}.click(); true"));
        self.wait("document.querySelector('.review-file .err')?.textContent.includes('storage is unavailable')");
        self.wait("document.querySelector('.reload-notice')?.textContent.includes('storage is unavailable')");
        for s in ["hidden", "visible"] {
            self.visibility(s, true);
            self.no_reload();
        }
        assert_eq!(self.b.js(&format!("sessionStorage.getItem({keyj})")), Value::Null);
        self.toggle(2);
        self.field_value(&text);

        // Text alone is not enough: visibility still cannot discard the unpersisted take ID.
        let text_only = json!({"text": text, "takeIds": []}).to_string();
        self.b.js(&format!("window.__restoreDraftWrites(); sessionStorage.setItem({keyj}, {}); true", js_str(&text_only)));
        self.visibility("hidden", true);
        self.no_reload();
        assert_eq!(self.b.js(&format!("JSON.parse(sessionStorage.getItem({keyj})).takeIds")), json!([]));
        let saved = json!({"text": format!("{text} (saved)"), "takeIds": [take]});
        self.visibility("visible", true);
        self.b.ab(&["focus", NOTE]);
        self.b.ab(&["press", "End"]);
        self.b.ab(&["type", NOTE, " (saved)"]); // append without clearing the dictation link
        self.wait(&format!("JSON.parse(sessionStorage.getItem({keyj}) ?? '{{}}').text === {}", js_str(saved["text"].as_str().unwrap())));
        assert_eq!(self.b.js(&format!("JSON.parse(sessionStorage.getItem({keyj}))")), saved);

        // Unrelated unsent input is protected by the same automatic and manual checks.
        let chat = ".dock .composer textarea";
        self.b.ab(&["fill", chat, "Keep unrelated unsent text"]);
        self.b.js(&format!("{RELOAD}.click(); true"));
        self.wait("document.querySelector('.review-file .err')?.textContent.includes('other unsent text')");
        self.visibility("hidden", true);
        self.no_reload();
        // Visible until the retry, so a normal visible SSE tick cannot race it.
        self.visibility("visible", false);
        self.b.ab(&["fill", chat, ""]);
        if hidden_sse {
            self.visibility("hidden", true);
        } else {
            self.b.js(&format!("{RELOAD}.click(); true"));
        }
        self.wait("!window.__sameOldTab && !!document.querySelector('.review-card')");
        self.toggle(2);
        self.field_value(saved["text"].as_str().unwrap());
        assert_eq!(self.b.js(&format!("JSON.parse(sessionStorage.getItem({keyj}))")), saved);
        take
    }
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn viewer_hash_rollout_and_rollback_keep_review_drafts() {
    let sock = isolate(&[]);
    need_browser!();
    let dist_a = dist();
    let root = short_tmp("rollout");
    let home = root.path().join("home");
    let dist_b = root.path().join("next");
    rotate_viewer(&dist_a, &dist_b);
    let (chunk_a, chunk_b) = (viewer_chunk(&dist_a), viewer_chunk(&dist_b));
    assert_ne!(chunk_a, chunk_b);
    let _tmux = Tmux::new(&sock, &["boss"]);
    write(&home.join("settings.json"), r#"{"stt":{"keepAudio":true}}"#);
    worker(&home, "boss", "idle", "Synthetic boss");
    worker(&home, "cad-test", "idle", "Synthetic CAD worker");
    let model = root.path().join("sample.glb");
    std::fs::write(&model, glb::cad()).unwrap();
    let png = root.path().join("sibling.png");
    {
        use base64::Engine;
        let px = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        std::fs::write(&png, base64::engine::general_purpose::STANDARD.decode(px).unwrap()).unwrap();
    }
    let paths = perch_core::paths::Paths::new(home.clone());
    perch_core::reviews::add_review(&paths, "Rollout fixture", "Review without sending", "cad-test", &[&model, &png]).unwrap();
    let fake = root.path().join("fake.py");
    std::fs::write(&fake, FAKE).unwrap();
    let audio = root.path().join("fixture.wav");
    {
        let rate = 16_000u32;
        let mut out = perch_stt::store::wav_header(rate * 2 * 3, rate).to_vec();
        for i in 0..rate * 3 {
            let v = ((i as f64 * 440.0 * std::f64::consts::TAU / rate as f64).sin() * 12_000.0) as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&audio, out).unwrap();
    }
    let b = Browser::new(
        "rollout",
        &["--mute-audio", "--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream", &format!("--use-file-for-fake-audio-capture={}", audio.display())],
    );
    let mut r = Rollout { home: home.clone(), port: free_port(), stt: vec!["python3".into(), fake.to_string_lossy().into_owned()], srv: None, b };
    r.start(&dist_a, "A", None);
    let (st, hs, _) = r.srv().get(&format!("/assets/{chunk_a}"));
    assert_eq!(st, 200);
    assert!(header(&hs, "content-type").contains("javascript"), "{hs:?}");
    r.b.open(&r.srv().url("/#/overview"));
    r.b.viewport(1360, 900);
    r.wait("!!document.querySelector('.review-card') && !!document.querySelector('.dock .composer textarea')");

    let upgraded = r.keep_draft_across(&dist_b, "B", &chunk_a, "Upgrade SSE marker", false);
    let (st, hs, _) = r.srv().get(&format!("/assets/{chunk_b}"));
    assert_eq!(st, 200);
    assert!(header(&hs, "content-type").contains("javascript"), "{hs:?}");
    assert_eq!(r.b.js("performance.getEntriesByType('resource').some(r => r.name.includes('/assets/perch_viewer-'))"), json!(false));
    r.toggle(2);
    r.wait(&format!("!document.querySelector('{NOTE}')"));
    eprintln!("✓ upgrade: new viewer hash, SSE reload blocked while visible, draft and take ID kept");

    let rolled = r.keep_draft_across(&dist_a, "A", &chunk_b, "Rollback SSE marker", true);
    assert_ne!(rolled, upgraded);
    assert!(r.b.js_bool("document.querySelector('.review-file:nth-child(1) summary')?.textContent.startsWith('Inspect 3D')"));
    assert_eq!(std::fs::read_dir(home.join("reviews")).unwrap().count(), 1, "recovery did not send or retire any file");
    assert_eq!(r.srv().state()["reviews"][0]["reviewed"].as_array().map(Vec::len).unwrap_or(0), 0);
    assert!(r.b.page_errors().is_empty(), "{:?}", r.b.page_errors());
    eprintln!("✓ rollback: exact earlier dist, SSE reload blocked while hidden, retry by visibility after persistence");
}

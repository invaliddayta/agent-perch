//! Port of `test/e2e-voice-send.ts`, against the real server instead of a fake one: Chromium's
//! synthetic microphone (`--use-fake-device-for-media-stream`, `--use-file-for-fake-audio-capture`
//! with a generated 440 Hz WAV), the real AudioWorklet (`pcm-worklet.js`), the server's `/api/stt`
//! websocket with a fake recognizer speaking the `perch stt-worker` protocol (`fake-recognizer.ts`:
//! answers `<seconds> s at <rate>`, slowed down so the final arrives late), partial and final text,
//! and a send that joins the typed text with the dictated take (`takeIds` on `/api/chat`,
//! a `send` row in the dictation corpus).
//!
//! Per width (1360, 390) and form (boss composer, worker "tell" form in the sheet): type, dictate,
//! stop by sending (button or Enter; on desktop worker also a manual mic stop first), the send
//! waits for the delayed worklet flush and the final, a second submit while pending does not send
//! twice, the message is exactly `<About w: ><typed> <final>`, the field empties, the mic is off;
//! the phone worker form also carries a file. Two takes in one message are joined (text and both
//! take IDs on one corpus `send` row). Then an answer card keeps its take ID through edits,
//! and the Android bridge (`window.perchApp`) makes the take's client `android`.

mod browser;
use browser::*;
use serde_json::{json, Value};
use std::path::Path;

/// `fake-recognizer.ts` in Python (as `tests/stt.rs` does): ready line, then one reply per request.
const FAKE: &str = r#"
import json, os, sys, time
delay = float(os.environ.get("FAKE_STT_DELAY_MS", "20")) / 1000
print(json.dumps({"ready": True, "loadMs": 1}), flush=True)
inp = sys.stdin.buffer
while True:
    line = inp.readline()
    if not line: break
    h = json.loads(line)
    data = inp.read(h["bytes"])
    time.sleep(delay)
    print(json.dumps({"id": h["id"], "text": "%.1f s at %d" % (len(data) / 2 / h["rate"], h["rate"]), "ms": int(delay * 1000)}), flush=True)
"#;

/// Page instrumentation (init script; the microphone itself stays Chromium's fake device):
/// track the streams getUserMedia hands out, delay the worklet's stop request by 180 ms (longer
/// than the old 30 ms guess), and record what the STT socket sends and receives.
const INIT: &str = r#"
window.streams = [];
const gum = MediaDevices.prototype.getUserMedia;
MediaDevices.prototype.getUserMedia = async function (...a) { const s = await gum.apply(this, a); window.streams.push(s); return s; };
const Worklet = window.AudioWorkletNode;
window.AudioWorkletNode = class extends Worklet {
    constructor(...args) {
        super(...args);
        const post = this.port.postMessage.bind(this.port);
        this.port.postMessage = (...m) => { window.stoppingAt = Date.now(); setTimeout(() => post(...m), 180); };
    }
};
window.stt = { bytes: 0, atPartial: -1, stops: [] };
const send = WebSocket.prototype.send;
WebSocket.prototype.send = function (d) {
    if (this.url.endsWith('/api/stt')) {
        if (typeof d === 'string') { if (d.includes('"stop"')) window.stt.stops.push({ at: Date.now(), bytes: window.stt.bytes }); }
        else window.stt.bytes += d.byteLength;
    }
    return send.call(this, d);
};
const om = Object.getOwnPropertyDescriptor(WebSocket.prototype, 'onmessage');
Object.defineProperty(WebSocket.prototype, 'onmessage', {
    configurable: true,
    get() { return om.get.call(this); },
    set(f) {
        om.set.call(this, (e) => {
            if (typeof e.data === 'string' && e.data.includes('"partial"') && window.stt.atPartial < 0) window.stt.atPartial = window.stt.bytes;
            return f(e);
        });
    },
});
"#;

/// 16 kHz mono 16-bit sine (Chromium loops the file).
fn wav(path: &Path, secs: u32) {
    let rate = 16_000u32;
    let n = rate * secs;
    let mut out = perch_stt::store::wav_header(n * 2, rate).to_vec();
    for i in 0..n {
        let v = ((i as f64 * 440.0 * 2.0 * std::f64::consts::PI / rate as f64).sin() * 12_000.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, out).unwrap();
}

fn chat_lines(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("chat.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|l: &Value| l["from"] == "user")
        .collect()
}

fn corpus(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("perch-dictation/index.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn final_re() -> regex::Regex {
    regex::Regex::new(r"^\d+\.\d s at 16000$").unwrap()
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn voice_send_with_fake_microphone() {
    let sock = isolate(&[]);
    need_browser!();
    let dist = dist();
    let root = short_tmp("voice");
    let home = root.path().join("home");
    let _tmux = Tmux::new(&sock, &["boss", "test-worker"]);
    write(&home.join("settings.json"), r#"{"stt":{"keepAudio":true}}"#);
    worker(&home, "boss", "idle", "Synthetic boss");
    worker(&home, "test-worker", "idle", "fake worker");
    let fake = root.path().join("fake.py");
    std::fs::write(&fake, FAKE).unwrap();
    let mut cfg = config(&home);
    cfg.stt_cmd = vec!["env".into(), "FAKE_STT_DELAY_MS=1200".into(), "python3".into(), fake.to_string_lossy().into_owned()];
    let srv = Server::start(&home, &dist, 0, cfg);

    let audio = root.path().join("tone.wav");
    wav(&audio, 3);
    let init = root.path().join("init.js");
    std::fs::write(&init, INIT).unwrap();
    let mut b = Browser::new(
        "voice",
        &[
            "--mute-audio",
            "--use-fake-device-for-media-stream",
            "--use-fake-ui-for-media-stream",
            &format!("--use-file-for-fake-audio-capture={}", audio.display()),
        ],
    );
    b.init_script(&init);
    b.open(&srv.url("/#/boss"));
    b.open(&srv.url("/#/boss")); // a fresh session's first navigation can come up broken
    let re = final_re();
    for (width, height) in [(1360u32, 900u32), (390, 844)] {
        let phone = width < 900;
        b.viewport(width, height);
        // Both layouts have a composer, but resizing remounts it. Wait for the right one.
        b.wait_sel(&format!("{} .composer", if phone { ".app.phone" } else { ".dock" }));
        assert_eq!(b.js("innerWidth"), json!(width));
        for worker_chat in [false, true] {
            if worker_chat {
                if phone {
                    b.js("location.hash = '#/overview'; true");
                    b.wait_sel(".view.overview .card");
                }
                b.click_el(".card");
                b.wait_sel(".tell");
            }
            let form = if worker_chat { ".tell" } else { ".composer" };
            let field = format!("{form} {}", if worker_chat { "input.txt" } else { "textarea" });
            let mic = format!("{form} .micbtn");
            let send = format!("{form} {}", if worker_chat { "button.btn" } else { ".sendbtn" });
            let count = chat_lines(&home).len();
            let typed = format!("Typed at {width}px:");
            b.ab(&["fill", &field, &typed]);
            assert_eq!(b.js(&format!("document.querySelector('{field}').value")), json!(typed));
            let attach = worker_chat && phone;
            if attach {
                let f = b.tmp().join("test.txt");
                std::fs::write(&f, "fake attachment").unwrap();
                b.ab(&["upload", &format!("{form} input[type=file]"), f.to_str().unwrap()]);
                b.wait_sel(&format!("{form} .pfile"));
            }
            let files_before = std::fs::read_dir(home.join("files")).map(|d| d.count()).unwrap_or(0);
            b.js("window.stt = { bytes: 0, atPartial: -1, stops: [] }; true");
            // Start via keyboard: headless pointer hit-testing can lag a resize or a sheet opening.
            b.ab(&["focus", &mic]);
            b.ab(&["press", "Space"]);
            b.wait_ms(&format!("/^\\d+\\.\\d s at 16000$/.test(document.querySelector('{form} .vpartial')?.textContent ?? '')"), 20_000);
            if !phone && worker_chat {
                // Send while a manual mic stop is in progress.
                b.ab(&["focus", &mic]);
                b.ab(&["press", "Space"]);
            }
            if phone == worker_chat {
                b.click(&send);
            } else {
                b.ab(&["focus", &field]);
                b.ab(&["press", "Enter"]);
            }
            b.wait(&format!(
                "document.querySelector('{mic}')?.classList.contains('finishing') && streams.at(-1).getTracks().every(t => t.readyState === 'ended')"
            ));
            let st = b.js("[window.stt, window.stoppingAt]");
            let stops = st[0]["stops"].as_array().unwrap();
            assert_eq!(stops.len(), 1, "one STT stop per take: {st}");
            assert!(stops[0]["at"].as_f64().unwrap() - st[1].as_f64().unwrap() >= 150.0, "awaited the delayed worklet flush: {st}");
            assert!(stops[0]["bytes"].as_f64().unwrap() > st[0]["atPartial"].as_f64().unwrap(), "audio after the first hypothesis made it to STT: {st}");
            // The final is still being decoded (1.2 s): nothing sent, nothing uploaded yet.
            assert_eq!(chat_lines(&home).len(), count, "not sent while final was pending");
            assert_eq!(std::fs::read_dir(home.join("files")).map(|d| d.count()).unwrap_or(0), files_before, "no upload while final was pending");
            // Submit again even though the button is disabled; the same transaction must win.
            b.js(&format!("document.querySelector('{form}').dispatchEvent(new Event('submit', {{ cancelable: true }})); true"));
            let about = if worker_chat { "About test-worker: " } else { "" };
            b.wait_ms(
                &format!(
                    "[...document.querySelectorAll('.msg.user .bubble')].some(el => el.textContent.startsWith({}) && /^\\d+\\.\\d s at 16000$/.test(el.textContent.slice({})))",
                    js_str(&format!("{about}{typed} ")),
                    format!("{about}{typed} ").chars().count()
                ),
                20_000,
            );
            if worker_chat {
                b.wait("!document.querySelector('.tell')");
            } else {
                b.wait(&format!(
                    "document.querySelector('{field}').value === '' && !document.querySelector('{form} .vpartial') && document.querySelector('{mic}').classList.contains('idle')"
                ));
            }
            let lines = chat_lines(&home);
            assert_eq!(lines.len(), count + 1, "exactly one send: {:?}", &lines[count..]);
            let line = &lines[count];
            let text = line["text"].as_str().unwrap();
            let fin = text.strip_prefix(&format!("{about}{typed} ")).unwrap_or_else(|| panic!("{line}"));
            assert!(re.is_match(fin), "{line}");
            assert_eq!(line["files"].as_array().map(Vec::len).unwrap_or(0), usize::from(attach), "{line}");
            // The send carried exactly one take ID (`takeIds` on /api/chat): the corpus links it to
            // the sent text and its destination (`aboutWorker` for the worker form), and the take
            // is a web take.
            let to = if worker_chat { json!({"kind": "worker", "worker": "test-worker"}) } else { json!({"kind": "chat"}) };
            wait_for("take and send rows", 10, || {
                let rows = corpus(&home);
                rows.iter().filter(|r| r["type"] == "send" && r["sentText"] == text && r["to"] == to).any(|r| {
                    r["takeIds"].as_array().is_some_and(|ids| {
                        ids.len() == 1 && rows.iter().any(|t| t["type"] == "take" && t["id"] == ids[0] && t["client"] == "web")
                    })
                })
            });
            if worker_chat {
                if phone {
                    b.js("location.hash = '#/overview'; true");
                    b.wait_sel(".view.overview .card");
                }
                b.click_el(".card");
                b.wait_sel(".tell");
                assert_eq!(b.js(&format!("document.querySelector('{field}').value")), json!(""));
                b.click(".sheet button[aria-label='Close']");
                b.wait("!document.querySelector('.sheet')");
            }
            eprintln!("✓ {width}px {}: one complete send, empty field, mic off", if worker_chat { "worker" } else { "boss" });
        }
    }

    // Two takes in one message: the send joins them (text and both take IDs).
    b.viewport(1360, 900);
    b.wait_sel(".dock .composer");
    let (field, mic) = (".dock .composer textarea", ".dock .composer .micbtn");
    b.ab(&["fill", field, "Two takes:"]);
    for n in 1..=2 {
        b.ab(&["focus", mic]);
        b.ab(&["press", "Space"]);
        b.wait_ms("!!document.querySelector('.dock .composer .vpartial')", 20_000);
        b.ab(&["focus", mic]);
        b.ab(&["press", "Space"]);
        b.wait_ms(
            &format!(
                "document.querySelector('{mic}').classList.contains('idle') && /^Two takes:( \\d+\\.\\d s at 16000){{{n}}}$/.test(document.querySelector('{field}').value)"
            ),
            20_000,
        );
    }
    let joined = b.js(&format!("document.querySelector('{field}').value"));
    b.ab(&["focus", field]);
    b.ab(&["press", "Enter"]);
    b.wait(&format!("document.querySelector('{field}').value === ''"));
    let joined = joined.as_str().unwrap().to_string();
    wait_for("both takes linked to one send", 10, || {
        let rows = corpus(&home);
        rows.iter().any(|r| r["type"] == "send" && r["sentText"] == joined.as_str() && r["takeIds"].as_array().is_some_and(|ids| ids.len() == 2 && ids[0] != ids[1]))
    });
    assert_eq!(chat_lines(&home).last().unwrap()["text"], joined.as_str());
    eprintln!("✓ two takes, one send: text and take IDs joined");

    // An answer card keeps its take ID through edits; the Android bridge picks the client kind.
    write(&home.join("questions/q-test.json"), json!({"id": "q-test", "ts": now_ms(), "question": "synthetic question"}).to_string());
    b.wait_sel(".qcard .micbtn");
    b.js("window.perchApp = {}; true");
    b.ab(&["focus", ".qcard .micbtn"]);
    b.ab(&["press", "Space"]);
    b.wait_ms("!!document.querySelector('.qcard .vpartial')", 20_000);
    b.ab(&["focus", ".qcard .micbtn"]);
    b.ab(&["press", "Space"]);
    b.wait("document.querySelector('.qcard .micbtn')?.classList.contains('finishing') && streams.at(-1).getTracks().every(t => t.readyState === 'ended')");
    b.wait_ms("/^\\d+\\.\\d s at 16000$/.test(document.querySelector('.qcard .txt')?.value ?? '')", 20_000);
    b.ab(&["focus", ".qcard .txt"]);
    b.ab(&["press", "Control+a"]);
    b.ab(&["type", ".qcard .txt", "accepted edit"]);
    b.ab(&["press", "Enter"]);
    b.wait("!document.querySelector('.qcard')");
    let lines = chat_lines(&home);
    let line = lines.last().unwrap();
    assert_eq!(line["text"], "accepted edit", "{line}");
    wait_for("android take linked to the edited answer", 10, || {
        let rows = corpus(&home);
        rows.iter().filter(|r| r["type"] == "send" && r["sentText"] == "accepted edit" && r["to"]["questionId"] == "q-test").any(|r| {
            r["takeIds"].as_array().is_some_and(|ids| {
                ids.len() == 1 && rows.iter().any(|t| t["type"] == "take" && t["id"] == ids[0] && t["client"] == "android")
            })
        })
    });
    assert!(b.page_errors().is_empty(), "{:?}", b.page_errors());
    eprintln!("✓ answer card retains take ID through edits; Android bridge selects client kind");
}

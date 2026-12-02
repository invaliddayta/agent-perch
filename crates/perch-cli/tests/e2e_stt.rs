//! Port of TS `test/stt.ts` (fake recognizer mode) against the real `perch web` binary: the
//! protocol, partials and final, the server ending the take, 48 kHz, an odd rate refused, two
//! takes at once, the idle shutdown and restart, a recognizer crash mid-take and during the final
//! decode, and the missing model naming prepare-stt (the default `perch stt-worker`). The real
//! recognizer mode is `perch-web/tests/stt_store.rs`'s ignored test. Cross-origin refusal is in
//! `perch-web/tests/web.rs`.
mod common;

use common::ws::{Frame, Ws};
use common::{TestEnv, Web};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::time::Duration;

/// `test/fake-recognizer.ts`: answers "<seconds> s at <rate>". FAKE_STT_DIE_AFTER=n exits after n
/// replies, FAKE_STT_DIE_ON=n instead of the n-th reply (once per marker file FAKE_STT_ONCE).
const FAKE: &str = r#"
import json, os, sys, time
die_after = int(os.environ.get("FAKE_STT_DIE_AFTER") or 0)
die_on = int(os.environ.get("FAKE_STT_DIE_ON") or 0)
once = os.environ.get("FAKE_STT_ONCE")
delay = int(os.environ.get("FAKE_STT_DELAY_MS") or 20)
def die():
    if once and os.path.exists(once): return
    if once: open(once, "w").close()
    os._exit(3)
def out(m): sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
out({"ready": True, "loadMs": 1})
inp = sys.stdin.buffer
replies = 0
while True:
    line = inp.readline()
    if not line: break
    req = json.loads(line)
    inp.read(req["bytes"])
    time.sleep(delay / 1000)
    if die_on and replies + 1 == die_on: die()
    out({"id": req["id"], "text": "%.1f s at %d" % (req["bytes"] / 2 / req["rate"], req["rate"]), "ms": delay})
    replies += 1
    if replies == die_after: die()
"#;

struct Take {
    msgs: Vec<Value>,
    code: Option<u16>,
}

impl Take {
    fn final_text(&self) -> Option<&str> {
        self.msgs.iter().find(|m| m["type"] == "final").and_then(|m| m["text"].as_str())
    }
    fn types(&self) -> String {
        self.msgs.iter().map(|m| m["type"].as_str().unwrap_or("?")).collect::<Vec<_>>().join(" ")
    }
}

/// One take: stream `secs` of silence at `rate` in 100 ms blocks (real time / `speed`), then stop.
fn take(addr: SocketAddr, secs: f64, rate: u32, speed: f64) -> Take {
    take_waiting(addr, secs, rate, speed, Duration::from_secs(30))
}

/// As [`take`], giving up on the server's close after `wait` (TS waited 30 s in every case).
fn take_waiting(addr: SocketAddr, secs: f64, rate: u32, speed: f64, wait: Duration) -> Take {
    let mut ws = Ws::connect(addr, "/api/stt", Some(&format!("http://{addr}"))).expect("upgrade");
    ws.set_timeout(wait);
    ws.text(&json!({ "type": "start", "rate": rate }).to_string());
    let pcm = vec![0u8; (secs * rate as f64).round() as usize * 2];
    let block = (rate as f64 / 10.0).round() as usize * 2;
    for c in pcm.chunks(block) {
        ws.binary(c);
        std::thread::sleep(Duration::from_secs_f64(0.1 / speed));
    }
    ws.text(r#"{"type":"stop"}"#);
    let (mut msgs, mut code) = (Vec::new(), None);
    while let Some(f) = ws.next() {
        match f {
            Frame::Text(t) => msgs.push(serde_json::from_str(&t).unwrap_or(Value::Null)),
            Frame::Close(c) => {
                code = Some(c);
                break;
            }
            Frame::Binary(_) => {}
        }
    }
    Take { msgs, code }
}

fn addr(web: &Web) -> SocketAddr {
    *web.listening.iter().find(|a| a.ip().is_loopback()).unwrap_or_else(|| panic!("perch web did not come up: {}", web.log()))
}

#[test]
fn dictation_with_a_fake_recognizer() {
    let env = TestEnv::new("e2e-stt");
    let fake = env.root.join("fake-recognizer.py");
    std::fs::write(&fake, FAKE).unwrap();
    let cmd = format!("python3 {}", fake.display());
    let mut c = common::Checks::default();

    let web = env.web_with(&[("PERCH_STT_CMD", &cmd), ("PERCH_STT_IDLE_MIN", "0.05")]);
    let a = addr(&web);
    let t = take(a, 2.5, 16000, 2.0);
    let types: Vec<&str> = t.msgs.iter().map(|m| m["type"].as_str().unwrap_or("")).collect();
    c.ok(types.first() == Some(&"ready") && types.contains(&"partial") && types.last() == Some(&"final"), format!("ready, live partials, final ({})", t.types()));
    let fin = t.msgs.iter().find(|m| m["type"] == "final").cloned().unwrap_or(Value::Null);
    c.ok(fin["text"] == "2.5 s at 16000" && fin["audioMs"] == 2500, format!("final covers all the audio ({fin})"));
    c.ok(t.code == Some(1000), format!("the server ends the take ({:?})", t.code));
    c.ok(take(a, 1.0, 48000, 4.0).final_text() == Some("1.0 s at 48000"), "48 kHz from browsers that cannot record at 16 kHz");
    // The socket stays open after the refusal (as in TS): no need to wait 30 s for a close.
    let bad = take_waiting(a, 0.1, 12345, 4.0, Duration::from_secs(1));
    c.ok(bad.msgs.first().is_some_and(|m| m["type"] == "error" && m["message"].as_str().unwrap_or("").contains("rate")), format!("odd sample rate refused ({:?})", bad.msgs.first()));
    let (c1, c2) = std::thread::scope(|s| {
        let h1 = s.spawn(|| take(a, 1.5, 16000, 2.0));
        let h2 = s.spawn(|| take(a, 1.0, 16000, 2.0));
        (h1.join().unwrap(), h2.join().unwrap())
    });
    c.ok(c1.final_text() == Some("1.5 s at 16000") && c2.final_text() == Some("1.0 s at 16000"), "two takes at once each get their own text");
    // The idle timer (3 s here) ends the recognizer; the next take starts it again.
    std::thread::sleep(Duration::from_millis(4500));
    c.ok(web.log().contains("recognizer ended (idle)"), "recognizer ended after the idle time");
    c.ok(take(a, 1.0, 16000, 4.0).final_text() == Some("1.0 s at 16000"), "and starts again on the next take");
    drop(web);

    // The recognizer crashes during a take (after its first answer): started again, the take
    // still gets its final text.
    let web = env.web_with(&[("PERCH_STT_CMD", &cmd), ("FAKE_STT_DIE_AFTER", "1")]);
    let a = addr(&web);
    let e1 = take(a, 2.0, 16000, 1.0);
    c.ok(e1.final_text() == Some("2.0 s at 16000"), format!("crash: restarted, the take still finishes ({})", e1.types()));
    c.ok(take(a, 0.3, 16000, 4.0).final_text() == Some("0.3 s at 16000"), "the next take gets a new recognizer");
    c.ok(web.log().matches("recognizer ready").count() >= 2, "started twice");
    drop(web);

    // It crashes while decoding the final text: tried once more.
    let once = env.root.join("once");
    let web = env.web_with(&[("PERCH_STT_CMD", &cmd), ("FAKE_STT_DIE_ON", "1"), ("FAKE_STT_ONCE", &once.to_string_lossy())]);
    let f = take(addr(&web), 0.3, 16000, 4.0);
    c.ok(f.final_text() == Some("0.3 s at 16000"), format!("crash during the final decode: retried ({})", f.types()));
    drop(web);

    // No model: the default recognizer (`perch stt-worker`) says how to get one.
    let web = env.web_with(&[("PERCH_STT_MODEL", "/nonexistent"), ("PERCH_STT_CMD", "")]);
    let m = take(addr(&web), 0.3, 16000, 4.0);
    let err = m.msgs.iter().find(|x| x["type"] == "error").cloned().unwrap_or(Value::Null);
    c.ok(err["message"].as_str().unwrap_or("").contains("prepare-stt"), format!("no model: says how to get it ({err})"));
    drop(web);
    c.finish();
}

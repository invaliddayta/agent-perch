//! Dictation (port of `voice.ts` + `voicebtn.tsx`): the microphone is streamed over `/api/stt`
//! as 16-bit PCM from an AudioWorklet (`/pcm-worklet.js`, the one unavoidable JS shim) and
//! recognized on the dashboard's machine. Only text and take IDs come back.

use super::dom::{VNode, h, request_render, when};
use super::ui::icon;
use super::util::*;
use crate::signal::{LocalFuture, Signal};
use crate::voice_draft::{
    DraftState, MAX_RECORDING_MS, Phase, Voice, VoiceDraft, VoiceSink, VoiceState, final_timeout_ms,
};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AudioContext, AudioContextOptions, AudioWorkletNode, AudioWorkletNodeOptions, MediaStream,
    MediaStreamConstraints, MessageEvent, WebSocket,
};

/// The hashed worklet URL from `<meta name="perch-worklet">` (scripts/build-web.sh).
fn worklet_url() -> String {
    doc()
        .query_selector("meta[name=perch-worklet]")
        .ok()
        .flatten()
        .and_then(|m| m.get_attribute("content"))
        .unwrap_or_else(|| "/pcm-worklet.js".into())
}

const RATE: f32 = 16_000.0;

thread_local! {
    /// Only one composer can capture at a time.
    static MIC_HELD: Cell<bool> = const { Cell::new(false) };
}

struct Take {
    ws: WebSocket,
    ctx: AudioContext,
    stream: RefCell<Option<MediaStream>>,
    node: RefCell<Option<AudioWorkletNode>>,
    queued: RefCell<Vec<JsValue>>,
    sealed: Cell<bool>,
    started_at: Cell<f64>,
    timer: Cell<i32>,
    finished: RefCell<Option<Signal<Result<(), String>>>>,
    released: Cell<bool>,
}

struct Inner {
    sink: Rc<dyn VoiceSink>,
    take: RefCell<Option<Rc<Take>>>,
}

#[derive(Clone)]
pub struct WebVoice(Rc<Inner>);

impl WebVoice {
    pub fn create(sink: Rc<dyn VoiceSink>) -> Rc<dyn Voice> {
        Rc::new(WebVoice(Rc::new(Inner {
            sink,
            take: RefCell::new(None),
        })))
    }
}

fn is_current(inner: &Inner, t: &Rc<Take>) -> bool {
    inner
        .take
        .borrow()
        .as_ref()
        .is_some_and(|c| Rc::ptr_eq(c, t))
}

fn release(t: &Take) {
    if t.released.replace(true) {
        return;
    }
    if let Some(s) = t.stream.borrow().as_ref() {
        for tr in s.get_tracks().iter() {
            if let Ok(tr) = tr.dyn_into::<web_sys::MediaStreamTrack>() {
                tr.stop();
            }
        }
    }
    if let Some(n) = t.node.borrow().as_ref() {
        let _ = n.disconnect();
    }
    if let Ok(p) = t.ctx.close() {
        let noop = Closure::<dyn FnMut(JsValue)>::new(|_| {});
        let _ = p.catch(&noop);
        noop.forget();
    }
}

fn end(inner: &Inner, t: &Rc<Take>) {
    *inner.take.borrow_mut() = None;
    MIC_HELD.with(|m| m.set(false));
    clear_timeout(t.timer.get());
    release(t);
    // The callbacks stay with the socket (JS owns them) but see a stale take and do nothing.
    let _ = t.ws.close();
}

fn fail(inner: &Inner, t: &Rc<Take>, message: &str) {
    if !is_current(inner, t) {
        return;
    }
    end(inner, t);
    inner.sink.on_state(VoiceState::new(Phase::Error, message));
    if let Some(f) = t.finished.borrow().as_ref() {
        f.set(Err(message.to_string()));
    }
}

impl WebVoice {
    async fn start_inner(self) {
        let inner = &self.0;
        if inner.take.borrow().is_some() {
            return;
        }
        if MIC_HELD.with(Cell::get) {
            return inner.sink.on_state(VoiceState::new(
                Phase::Error,
                "Stop dictation in the other chat first.",
            ));
        }
        let nav = win().navigator();
        let has_gum = nav
            .media_devices()
            .ok()
            .is_some_and(|m| js_sys::Reflect::has(&m, &"getUserMedia".into()).unwrap_or(false));
        let has_worklet = js_sys::Reflect::has(&win(), &"AudioWorkletNode".into()).unwrap_or(false);
        if !has_gum || !has_worklet {
            return inner.sink.on_state(VoiceState::new(
                Phase::Error,
                "Audio recording is not supported by this browser or requires HTTPS.",
            ));
        }
        inner
            .sink
            .on_state(VoiceState::new(Phase::Starting, "starting the microphone…"));
        // Start inside the tap: on Safari, the microphone prompt can outlast the user gesture.
        let opts = AudioContextOptions::new();
        opts.set_sample_rate(RATE);
        let ctx =
            match AudioContext::new_with_context_options(&opts).or_else(|_| AudioContext::new()) {
                Ok(c) => c,
                Err(e) => {
                    return inner
                        .sink
                        .on_state(VoiceState::new(Phase::Error, err_text(&e)));
                }
            };
        let resumed = ctx.resume().ok();
        if let Some(p) = &resumed {
            let noop = Closure::<dyn FnMut(JsValue)>::new(|_| {});
            let _ = p.catch(&noop); // the permission prompt may still be open
            noop.forget();
        }
        let loc = win().location();
        let proto = if loc.protocol().unwrap_or_default() == "https:" {
            "wss"
        } else {
            "ws"
        };
        let ws = match WebSocket::new(&format!(
            "{proto}://{}/api/stt",
            loc.host().unwrap_or_default()
        )) {
            Ok(ws) => ws,
            Err(e) => {
                let _ = ctx.close();
                return inner
                    .sink
                    .on_state(VoiceState::new(Phase::Error, err_text(&e)));
            }
        };
        ws.set_binary_type(web_sys::BinaryType::Arraybuffer);
        let t = Rc::new(Take {
            ws: ws.clone(),
            ctx: ctx.clone(),
            stream: RefCell::new(None),
            node: RefCell::new(None),
            queued: RefCell::new(Vec::new()),
            sealed: Cell::new(false),
            started_at: Cell::new(0.0),
            timer: Cell::new(0),
            finished: RefCell::new(None),
            released: Cell::new(false),
        });
        *inner.take.borrow_mut() = Some(t.clone());
        MIC_HELD.with(|m| m.set(true));
        let weak_in: Weak<Inner> = Rc::downgrade(inner);
        let weak_t: Weak<Take> = Rc::downgrade(&t);
        let ctx_of = move || -> Option<(Rc<Inner>, Rc<Take>)> {
            let (i, t) = (weak_in.upgrade()?, weak_t.upgrade()?);
            is_current(&i, &t).then_some((i, t))
        };
        let stop_server = |ws: &WebSocket| {
            let _ = ws.send_with_str(r#"{"type":"stop"}"#);
        };
        {
            let c = ctx_of.clone();
            let onopen = Closure::<dyn FnMut()>::new(move || {
                let Some((_, t)) = c() else { return };
                let client = if perch_app().is_some() {
                    "android"
                } else {
                    "web"
                };
                let _ = t.ws.send_with_str(&crate::json::json!({ "type": "start", "rate": t.ctx.sample_rate(), "client": client }).to_string());
                for pcm in t.queued.borrow_mut().drain(..) {
                    if let Some(buf) = pcm.dyn_ref::<js_sys::ArrayBuffer>() {
                        let _ = t.ws.send_with_array_buffer(buf);
                    }
                }
                if t.sealed.get() {
                    stop_server(&t.ws);
                }
            });
            ws.set_onopen(Some(&onopen.into_js_value().unchecked_into()));
        }
        {
            let c = ctx_of.clone();
            let onmsg = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
                let Some((i, t)) = c() else { return };
                let Some(txt) = e.data().as_string() else {
                    return;
                };
                let Ok(m) = crate::json::parse(&txt) else {
                    return;
                };
                let s = |k: &str| m.get(k).and_then(|v| v.as_str()).map(String::from);
                match m.get("type").and_then(|v| v.as_str()) {
                    Some("partial") => i.sink.on_live(s("text"), s("takeId")),
                    Some("final") => {
                        end(&i, &t);
                        let text = s("text").unwrap_or_default();
                        let empty = text.is_empty();
                        i.sink.on_text(text, s("takeId"));
                        i.sink.on_state(VoiceState::new(
                            Phase::Idle,
                            if empty { "No speech recognized." } else { "" },
                        ));
                        if let Some(f) = t.finished.borrow().as_ref() {
                            f.set(Ok(()));
                        }
                    }
                    Some("error") => fail(&i, &t, &s("message").unwrap_or_default()),
                    _ => {}
                }
            });
            ws.set_onmessage(Some(&onmsg.into_js_value().unchecked_into()));
        }
        {
            let c = ctx_of.clone();
            let onerr = Closure::<dyn FnMut()>::new(move || {
                if let Some((i, t)) = c() {
                    fail(&i, &t, "Lost the connection to the speech recognizer.");
                }
            });
            ws.set_onerror(Some(&onerr.into_js_value().unchecked_into()));
            let c = ctx_of.clone();
            let onclose = Closure::<dyn FnMut()>::new(move || {
                if let Some((i, t)) = c() {
                    fail(&i, &t, "The speech recognizer closed the connection.");
                }
            });
            ws.set_onclose(Some(&onclose.into_js_value().unchecked_into()));
        }
        if let Err(message) = self.capture(&t, resumed, ctx_of.clone()).await {
            fail(inner, &t, &message);
        }
    }

    async fn capture(
        &self,
        t: &Rc<Take>,
        resumed: Option<js_sys::Promise>,
        ctx_of: impl Fn() -> Option<(Rc<Inner>, Rc<Take>)> + Clone + 'static,
    ) -> Result<(), String> {
        let inner = &self.0;
        let denied = |e: JsValue| -> String {
            if js_sys::Reflect::get(&e, &"name".into())
                .ok()
                .and_then(|n| n.as_string())
                .as_deref()
                == Some("NotAllowedError")
            {
                "Microphone access was denied.".into()
            } else {
                err_text(&e)
            }
        };
        let md = win().navigator().media_devices().map_err(denied)?;
        let cons = MediaStreamConstraints::new();
        cons.set_audio(&js_sys::JSON::parse(r#"{"channelCount":1,"echoCancellation":true,"noiseSuppression":true,"autoGainControl":true}"#).unwrap_or(JsValue::NULL));
        let stream: MediaStream =
            JsFuture::from(md.get_user_media_with_constraints(&cons).map_err(denied)?)
                .await
                .map_err(denied)?
                .unchecked_into();
        if !is_current(inner, t) {
            // Permission can be granted after cancellation already released the take.
            for tr in stream.get_tracks().iter() {
                if let Ok(tr) = tr.dyn_into::<web_sys::MediaStreamTrack>() {
                    tr.stop();
                }
            }
            return Ok(());
        }
        // `Clone::clone`, not `stream.clone()`: web-sys's inherent `MediaStream::clone` is JS
        // `MediaStream.clone()`, a second stream with its own tracks; stopping those left the
        // microphone on after every take (found by tests/browser_voice.rs).
        *t.stream.borrow_mut() = Some(Clone::clone(&stream));
        if let Some(p) = resumed {
            JsFuture::from(p).await.map_err(|e| err_text(&e))?;
        }
        if !is_current(inner, t) {
            return Ok(());
        }
        let worklet = t.ctx.audio_worklet().map_err(|e| err_text(&e))?;
        JsFuture::from(
            worklet
                .add_module(&worklet_url())
                .map_err(|e| err_text(&e))?,
        )
        .await
        .map_err(|e| err_text(&e))?;
        if !is_current(inner, t) {
            return Ok(());
        }
        let nopts = AudioWorkletNodeOptions::new();
        nopts.set_processor_options(Some(
            &js_sys::JSON::parse(&format!(
                "{{\"sampleRate\":{}}}",
                crate::fmt::num(t.ctx.sample_rate() as f64)
            ))
            .unwrap_or(JsValue::NULL)
            .unchecked_into(),
        ));
        let node =
            AudioWorkletNode::new_with_options(&t.ctx, "pcm", &nopts).map_err(|e| err_text(&e))?;
        *t.node.borrow_mut() = Some(node.clone());
        {
            let c = ctx_of.clone();
            let onerr = Closure::<dyn FnMut()>::new(move || {
                if let Some((i, t)) = c() {
                    fail(&i, &t, "The microphone recorder stopped unexpectedly.");
                }
            });
            node.set_onprocessorerror(Some(&onerr.into_js_value().unchecked_into()));
        }
        {
            let c = ctx_of.clone();
            let onmsg = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
                let Some((_, t)) = c() else { return };
                if t.sealed.get() {
                    return;
                }
                let data = e.data();
                if data.is_null() {
                    t.sealed.set(true);
                    release(&t);
                    if t.ws.ready_state() == WebSocket::OPEN {
                        let _ = t.ws.send_with_str(r#"{"type":"stop"}"#);
                    }
                } else if t.ws.ready_state() == WebSocket::OPEN {
                    if let Some(buf) = data.dyn_ref::<js_sys::ArrayBuffer>() {
                        let _ = t.ws.send_with_array_buffer(buf);
                    }
                } else if t.ws.ready_state() == WebSocket::CONNECTING {
                    t.queued.borrow_mut().push(data);
                }
            });
            node.port()
                .map_err(|e| err_text(&e))?
                .set_onmessage(Some(&onmsg.into_js_value().unchecked_into()));
        }
        let src = t
            .ctx
            .create_media_stream_source(&stream)
            .map_err(|e| err_text(&e))?;
        src.connect_with_audio_node(&node)
            .map_err(|e| err_text(&e))?;
        let me = self.clone();
        t.started_at.set(js_sys::Date::now());
        t.timer.set(timeout(MAX_RECORDING_MS, move || {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = me.stop().await;
            });
        }));
        inner
            .sink
            .on_state(VoiceState::new(Phase::Recording, "listening…"));
        Ok(())
    }
}

impl Voice for WebVoice {
    fn start(&self) -> LocalFuture<()> {
        Box::pin(self.clone().start_inner())
    }

    fn stop(&self) -> LocalFuture<Result<(), String>> {
        let inner = self.0.clone();
        let t = inner.take.borrow().clone();
        let Some(t) = t.filter(|t| t.node.borrow().is_some()) else {
            return Box::pin(async { Ok(()) });
        };
        if let Some(f) = t.finished.borrow().clone() {
            return Box::pin(f);
        }
        let finished = Signal::new();
        *t.finished.borrow_mut() = Some(finished.clone());
        clear_timeout(t.timer.get());
        let started = t.started_at.get();
        let elapsed = if started > 0.0 {
            (js_sys::Date::now() - started).max(0.0)
        } else {
            0.0
        };
        let (wi, wt) = (Rc::downgrade(&inner), Rc::downgrade(&t));
        t.timer.set(timeout(final_timeout_ms(elapsed), move || {
            if let (Some(i), Some(t)) = (wi.upgrade(), wt.upgrade()) {
                fail(&i, &t, "Timed out waiting for the final dictation.");
            }
        }));
        inner
            .sink
            .on_state(VoiceState::new(Phase::Finishing, "finishing…"));
        if let Some(n) = t.node.borrow().as_ref()
            && let Ok(p) = n.port()
        {
            let _ = p.post_message(&JsValue::from_str("stop"));
        }
        Box::pin(finished)
    }

    fn cancel(&self) {
        let t = self.0.take.borrow().clone();
        let Some(t) = t else { return };
        end(&self.0, &t);
        self.0.sink.on_live(None, None);
        self.0.sink.on_state(VoiceState::new(Phase::Idle, ""));
        if let Some(f) = t.finished.borrow().as_ref() {
            f.set(Err("Dictation was cancelled.".into()));
        }
    }
}

// ------------------------------------------------------------------ composer helpers (voicebtn.tsx)

/// A new draft whose changes re-render the page.
pub fn new_draft(initial: String, take_ids: Vec<String>) -> VoiceDraft {
    VoiceDraft::new(initial, |_| request_render(), WebVoice::create, take_ids)
}

fn usable() -> bool {
    secure_context()
        && win()
            .navigator()
            .media_devices()
            .ok()
            .is_some_and(|m| js_sys::Reflect::has(&m, &"getUserMedia".into()).unwrap_or(false))
}

/// The same page on the dashboard's HTTPS address, when there is one and this is not it.
pub fn secure_here(url: Option<&str>) -> Option<String> {
    let url = url.filter(|u| !u.is_empty())?;
    if secure_context() {
        return None;
    }
    Some(format!(
        "{url}/{}",
        win().location().hash().unwrap_or_default()
    ))
}

pub fn voice_status(draft: &VoiceDraft, state: &DraftState, secure_url: Option<&str>) -> VNode {
    let VoiceState { phase, message } = &state.voice;
    if message.is_empty() && state.partial.is_empty() {
        return VNode::Empty;
    }
    let go = secure_here(secure_url);
    let active = matches!(phase, Phase::Starting | Phase::Recording | Phase::Finishing);
    let d = draft.clone();
    let status: VNode = match go.filter(|_| !usable()) {
        Some(url) => h("span")
            .attr("role", "status")
            .txt("The mic needs the secure address: ")
            .child(h("a").href(url).txt("open it"))
            .into(),
        None => h("span").attr("role", "status").txt(message.clone()).into(),
    };
    h("div")
        .class("vnote")
        .child(
            h("div")
                .class(if *phase == Phase::Error { "err" } else { "" })
                .child(status)
                .child(when(active, || {
                    h("button")
                        .class("link")
                        .typ("button")
                        .click(move |_| d.cancel())
                        .txt("Cancel dictation")
                        .into()
                })),
        )
        .child(when(!state.partial.is_empty(), || {
            h("div").class("vpartial").txt(state.partial.clone()).into()
        }))
        .into()
}

pub fn voice_button(draft: &VoiceDraft, state: &DraftState, busy: bool) -> VNode {
    let ph = state.voice.phase;
    let label = if ph == Phase::Recording {
        "Stop dictation"
    } else {
        "Dictate"
    };
    let d = draft.clone();
    h("button")
        .typ("button")
        .class(format!(
            "micbtn {} {}",
            ph.as_str(),
            if usable() { "" } else { "off" }
        ))
        .attr("aria-label", label)
        .title(label)
        .disabled(busy || ph == Phase::Starting || ph == Phase::Finishing)
        .click(move |_| {
            let f = d.toggle();
            wasm_bindgen_futures::spawn_local(f);
        })
        .child(match ph {
            Phase::Recording => icon("stop", 16),
            Phase::Starting | Phase::Finishing => h("span").class("spin").into(),
            _ => icon("mic", 18),
        })
        .into()
}

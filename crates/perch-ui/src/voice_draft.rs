//! A composer's draft and single send transaction (port of `voice-draft.ts`). Independent of
//! rendering and of the chat API; the microphone side is behind the [`Voice`] trait (the browser
//! implementation is `web::voice`, the tests use a scripted fake).

use crate::signal::LocalFuture;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// Maximum client-side dictation duration (15 min) before auto-stopping to bound memory.
pub const MAX_RECORDING_MS: i32 = 900_000;
/// Minimum timeout waiting for the server's final dictation response after Stop (60 s).
pub const FINAL_TIMEOUT_MIN_MS: i32 = 60_000;
/// Upper bound on the final-dictation wait timeout (5 min), covering cold restart + full re-decode.
pub const FINAL_TIMEOUT_MAX_MS: i32 = 300_000;

/// Final-dictation wait timeout scaled by recording duration: 60 s base + 15 s per minute
/// recorded, clamped to `[60 s, 300 s]`.
pub fn final_timeout_ms(elapsed_ms: f64) -> i32 {
    let extra = if elapsed_ms.is_finite() && elapsed_ms > 0.0 {
        (elapsed_ms / 4.0) as i32
    } else {
        0
    };
    FINAL_TIMEOUT_MIN_MS
        .saturating_add(extra)
        .clamp(FINAL_TIMEOUT_MIN_MS, FINAL_TIMEOUT_MAX_MS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Starting,
    Recording,
    Finishing,
    Error,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Starting => "starting",
            Phase::Recording => "recording",
            Phase::Finishing => "finishing",
            Phase::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceState {
    pub phase: Phase,
    pub message: String,
}

impl VoiceState {
    pub fn new(phase: Phase, message: impl Into<String>) -> Self {
        VoiceState {
            phase,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftState {
    pub text: String,
    pub partial: String,
    pub take_ids: Vec<String>,
    pub voice: VoiceState,
    pub busy: bool,
}

fn recording_or_finishing(v: &VoiceState) -> bool {
    matches!(v.phase, Phase::Recording | Phase::Finishing)
}

/// Whether Send is possible: not busy, mic not starting, and text, an attachment (`extra`) or
/// a take in progress.
pub fn can_send(s: &DraftState, extra: bool) -> bool {
    !s.busy
        && s.voice.phase != Phase::Starting
        && (!s.text.trim().is_empty() || extra || recording_or_finishing(&s.voice))
}

fn append(draft: &str, spoken: &str) -> String {
    if spoken.trim().is_empty() {
        return draft.to_string();
    }
    let a = draft.trim_end();
    if a.is_empty() {
        spoken.trim().to_string()
    } else {
        format!("{a} {}", spoken.trim())
    }
}

/// The microphone: start a take, stop it (resolves after the final text was delivered through
/// the sink, or fails), cancel it.
pub trait Voice {
    fn start(&self) -> LocalFuture<()>;
    fn stop(&self) -> LocalFuture<Result<(), String>>;
    fn cancel(&self);
}

/// What a [`Voice`] reports back.
pub trait VoiceSink {
    fn on_state(&self, s: VoiceState);
    fn on_text(&self, text: String, take_id: Option<String>);
    fn on_live(&self, partial: Option<String>, take_id: Option<String>);
}

struct Inner {
    s: RefCell<DraftState>,
    closed: Cell<bool>,
    partial_id: RefCell<Option<String>>,
    changed: Box<dyn Fn(&DraftState)>,
    voice: RefCell<Option<Rc<dyn Voice>>>,
}

impl Inner {
    fn update(&self, f: impl FnOnce(&mut DraftState)) {
        let snapshot = {
            let mut s = self.s.borrow_mut();
            f(&mut s);
            s.clone()
        };
        if !self.closed.get() {
            (self.changed)(&snapshot);
        }
    }
    fn spoken(s: &mut DraftState, text: &str, take_id: Option<String>) {
        s.text = append(&s.text, text);
        s.partial.clear();
        if !text.trim().is_empty()
            && let Some(id) = take_id
        {
            s.take_ids.push(id);
        }
    }
}

struct Sink(Weak<Inner>);

impl VoiceSink for Sink {
    fn on_state(&self, v: VoiceState) {
        let Some(i) = self.0.upgrade() else { return };
        let pid = i.partial_id.borrow().clone();
        i.update(|s| {
            if v.phase == Phase::Error {
                let partial = s.partial.clone();
                Inner::spoken(s, &partial, pid);
            }
            s.voice = v;
        });
    }
    fn on_text(&self, text: String, take_id: Option<String>) {
        if let Some(i) = self.0.upgrade() {
            i.update(|s| Inner::spoken(s, &text, take_id));
        }
    }
    fn on_live(&self, partial: Option<String>, take_id: Option<String>) {
        if let Some(i) = self.0.upgrade() {
            *i.partial_id.borrow_mut() = take_id;
            i.update(|s| s.partial = partial.unwrap_or_default());
        }
    }
}

/// One composer's draft. Cheap to clone (shared).
#[derive(Clone)]
pub struct VoiceDraft(Rc<Inner>);

pub type Deliver = Box<dyn FnOnce(String, Vec<String>) -> LocalFuture<Result<(), String>>>;

impl VoiceDraft {
    pub fn new(
        initial: String,
        changed: impl Fn(&DraftState) + 'static,
        make_voice: impl FnOnce(Rc<dyn VoiceSink>) -> Rc<dyn Voice>,
        take_ids: Vec<String>,
    ) -> VoiceDraft {
        let inner = Rc::new(Inner {
            s: RefCell::new(DraftState {
                text: initial,
                partial: String::new(),
                take_ids,
                voice: VoiceState::new(Phase::Idle, ""),
                busy: false,
            }),
            closed: Cell::new(false),
            partial_id: RefCell::new(None),
            changed: Box::new(changed),
            voice: RefCell::new(None),
        });
        let voice = make_voice(Rc::new(Sink(Rc::downgrade(&inner))));
        *inner.voice.borrow_mut() = Some(voice);
        VoiceDraft(inner)
    }

    fn voice(&self) -> Option<Rc<dyn Voice>> {
        self.0.voice.borrow().clone()
    }

    pub fn state(&self) -> DraftState {
        self.0.s.borrow().clone()
    }

    pub fn edit(&self, text: String) {
        if self.0.s.borrow().busy {
            return;
        }
        self.0.update(|s| {
            if text.trim().is_empty() {
                s.take_ids.clear();
            }
            s.text = text;
        });
    }

    pub fn toggle(&self) -> LocalFuture<()> {
        let me = self.clone();
        Box::pin(async move {
            let (busy, phase) = {
                let s = me.0.s.borrow();
                (s.busy, s.voice.phase)
            };
            if busy || me.0.closed.get() {
                return;
            }
            let Some(v) = me.voice() else { return };
            if phase == Phase::Recording {
                let _ = v.stop().await;
            } else if phase != Phase::Starting && phase != Phase::Finishing {
                v.start().await;
            }
        })
    }

    pub fn cancel(&self) {
        if let Some(v) = self.voice() {
            v.cancel();
        }
    }

    pub fn dispose(&self) {
        self.0.closed.set(true);
        self.cancel();
    }

    /// `deliver` must fail on error; only an acknowledged send clears the draft.
    pub fn send(&self, deliver: Deliver, extra: bool) -> LocalFuture<Result<bool, String>> {
        let me = self.clone();
        Box::pin(async move {
            if me.0.closed.get() || !can_send(&me.0.s.borrow(), extra) {
                return Ok(false);
            }
            me.0.update(|s| s.busy = true); // synchronous guard, before waiting for STT or the server
            let r = me.send_inner(deliver, extra).await;
            me.0.update(|s| s.busy = false);
            r
        })
    }

    async fn send_inner(&self, deliver: Deliver, extra: bool) -> Result<bool, String> {
        let rec = recording_or_finishing(&self.0.s.borrow().voice);
        if rec
            && let Some(v) = self.voice()
            && v.stop().await.is_err()
        {
            return Ok(false); // voice reports the error; don't send an incomplete draft
        }
        let (text, ids) = {
            let s = self.0.s.borrow();
            (s.text.trim().to_string(), s.take_ids.clone())
        };
        if self.0.closed.get() || (text.is_empty() && !extra) {
            return Ok(false);
        }
        deliver(text, ids).await?;
        self.0.update(|s| {
            s.text.clear();
            s.partial.clear();
            s.take_ids.clear();
        });
        Ok(!self.0.closed.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::{LocalFuture, Signal};
    use std::task::{Context, Poll, Waker};

    /// Poll a future once with a no-op waker (tests drive futures step by step, like the TS
    /// tests interleave promises).
    fn poll_once<T>(f: &mut LocalFuture<T>) -> Poll<T> {
        f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    }

    /// The scripted microphone of `test/voice-draft.test.ts`.
    #[derive(Default)]
    struct Fake {
        sink: RefCell<Option<Rc<dyn VoiceSink>>>,
        done: RefCell<Option<Signal<Result<(), String>>>>,
        stops: Cell<usize>,
    }
    impl Fake {
        fn sink(&self) -> Rc<dyn VoiceSink> {
            self.sink.borrow().clone().unwrap()
        }
        fn close(&self) -> Option<Signal<Result<(), String>>> {
            let d = self.done.borrow_mut().take();
            self.sink().on_state(VoiceState::new(Phase::Idle, ""));
            d
        }
        fn live(&self, t: &str) {
            self.sink().on_live(Some(t.into()), None);
        }
        fn final_(&self, t: &str, id: Option<&str>) {
            self.sink().on_text(t.into(), id.map(String::from));
            if let Some(d) = self.close() {
                d.set(Ok(()));
            }
        }
        fn error(&self) {
            self.sink()
                .on_state(VoiceState::new(Phase::Error, "mic error"));
            if let Some(d) = self.done.borrow_mut().take() {
                d.set(Err("mic error".into()));
            }
        }
    }
    struct FakeVoice(Rc<Fake>);
    impl Voice for FakeVoice {
        fn start(&self) -> LocalFuture<()> {
            self.0
                .sink()
                .on_state(VoiceState::new(Phase::Recording, ""));
            Box::pin(async {})
        }
        fn stop(&self) -> LocalFuture<Result<(), String>> {
            let sig = {
                let mut d = self.0.done.borrow_mut();
                if d.is_none() {
                    self.0.stops.set(self.0.stops.get() + 1);
                    *d = Some(Signal::new());
                    drop(d);
                    self.0
                        .sink()
                        .on_state(VoiceState::new(Phase::Finishing, ""));
                    self.0.done.borrow().clone().unwrap()
                } else {
                    d.clone().unwrap()
                }
            };
            Box::pin(sig)
        }
        fn cancel(&self) {
            self.0.sink().on_live(None, None);
            if let Some(d) = self.0.close() {
                d.set(Err("cancelled".into()));
            }
        }
    }

    struct Fx {
        draft: VoiceDraft,
        fake: Rc<Fake>,
        sent: Rc<RefCell<Vec<String>>>,
    }
    fn fixture(initial: &str) -> Fx {
        let fake = Rc::new(Fake::default());
        let f2 = fake.clone();
        let draft = VoiceDraft::new(
            initial.into(),
            |_| {},
            move |sink| {
                *f2.sink.borrow_mut() = Some(sink);
                Rc::new(FakeVoice(f2.clone()))
            },
            vec![],
        );
        Fx {
            draft,
            fake,
            sent: Rc::new(RefCell::new(vec![])),
        }
    }
    impl Fx {
        fn send(&self) -> LocalFuture<Result<bool, String>> {
            let sent = self.sent.clone();
            self.draft.send(
                Box::new(move |t, _| {
                    sent.borrow_mut().push(t);
                    Box::pin(async { Ok(()) })
                }),
                false,
            )
        }
    }
    fn ready<T>(mut f: LocalFuture<T>) -> T {
        match poll_once(&mut f) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("future still pending"),
        }
    }
    fn failing() -> Deliver {
        Box::new(|_, _| Box::pin(async { Err("offline".to_string()) }))
    }

    #[test]
    fn recording_is_sendable_before_a_partial_waits_for_final_sends_once_clears() {
        let f = fixture("");
        ready(f.draft.toggle());
        assert!(can_send(&f.draft.state(), false));
        let mut sending = f.send();
        assert!(poll_once(&mut sending).is_pending());
        f.fake.live("First words");
        assert!(f.sent.borrow().is_empty());
        assert_eq!(ready(f.send()), Ok(false));
        f.fake.final_("First words and the last words.", None);
        assert_eq!(poll_once(&mut sending), Poll::Ready(Ok(true)));
        assert_eq!(f.fake.stops.get(), 1);
        assert_eq!(*f.sent.borrow(), ["First words and the last words."]);
        let s = f.draft.state();
        assert_eq!(
            (s.text.as_str(), s.partial.as_str(), s.busy, s.voice.phase),
            ("", "", false, Phase::Idle)
        );
    }

    #[test]
    fn send_joins_a_mic_stop_in_progress_and_combines_typed_and_final_text() {
        let f = fixture("Typed:");
        ready(f.draft.toggle());
        f.fake.live("draft hypothesis");
        f.draft.edit("Typed, then edited:".into());
        let mut stopping = f.draft.toggle();
        assert!(poll_once(&mut stopping).is_pending());
        let mut sending = f.send();
        assert!(poll_once(&mut sending).is_pending());
        assert!(f.sent.borrow().is_empty());
        f.fake.final_("complete speech", None);
        assert_eq!(poll_once(&mut stopping), Poll::Ready(()));
        assert_eq!(poll_once(&mut sending), Poll::Ready(Ok(true)));
        assert_eq!(f.fake.stops.get(), 1);
        assert_eq!(*f.sent.borrow(), ["Typed, then edited: complete speech"]);
        assert_eq!(f.draft.state().text, "");
    }

    #[test]
    fn cancelling_a_pending_send_keeps_typed_draft_not_partial_speech() {
        let f = fixture("keep me");
        ready(f.draft.toggle());
        f.fake.live("discard me");
        let mut sending = f.send();
        assert!(poll_once(&mut sending).is_pending());
        f.draft.cancel();
        assert_eq!(poll_once(&mut sending), Poll::Ready(Ok(false)));
        assert!(f.sent.borrow().is_empty());
        let s = f.draft.state();
        assert_eq!(
            (s.text.as_str(), s.partial.as_str(), s.busy),
            ("keep me", "", false)
        );
    }

    #[test]
    fn mic_error_during_pending_send_keeps_typed_and_last_speech_without_sending() {
        let f = fixture("keep me");
        ready(f.draft.toggle());
        f.fake.live("and me");
        let mut sending = f.send();
        assert!(poll_once(&mut sending).is_pending());
        f.fake.error();
        assert_eq!(poll_once(&mut sending), Poll::Ready(Ok(false)));
        assert!(f.sent.borrow().is_empty());
        let s = f.draft.state();
        assert_eq!(
            (s.text.as_str(), s.partial.as_str(), s.busy, s.voice.phase),
            ("keep me and me", "", false, Phase::Error)
        );
    }

    #[test]
    fn no_speech_and_no_typed_text_cannot_send_an_empty_message() {
        let f = fixture("");
        ready(f.draft.toggle());
        let mut sending = f.send();
        assert!(poll_once(&mut sending).is_pending());
        f.fake.final_("", None);
        assert_eq!(poll_once(&mut sending), Poll::Ready(Ok(false)));
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn api_error_or_unmount_doesnt_clear_or_send_a_draft() {
        let f = fixture("keep me");
        ready(f.draft.toggle());
        let mut sending = f.draft.send(failing(), false);
        assert!(poll_once(&mut sending).is_pending());
        f.fake.final_("also keep me", None);
        assert_eq!(poll_once(&mut sending), Poll::Ready(Err("offline".into())));
        let s = f.draft.state();
        assert_eq!((s.text.as_str(), s.busy), ("keep me also keep me", false));
        ready(f.draft.toggle());
        let mut closing = f.send();
        assert!(poll_once(&mut closing).is_pending());
        f.draft.dispose();
        assert_eq!(poll_once(&mut closing), Poll::Ready(Ok(false)));
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn take_ids_survive_edits_and_failed_sends_but_clear_on_success_or_empty_draft() {
        let f = fixture("");
        for id in ["first", "second"] {
            ready(f.draft.toggle());
            let mut stopping = f.draft.toggle();
            assert!(poll_once(&mut stopping).is_pending());
            f.fake.final_(id, Some(id));
            assert_eq!(poll_once(&mut stopping), Poll::Ready(()));
        }
        f.draft.edit("a correction".into());
        assert_eq!(ready(f.draft.send(failing(), false)), Err("offline".into()));
        assert_eq!(f.draft.state().take_ids, ["first", "second"]);
        let got = Rc::new(RefCell::new(None));
        let g = got.clone();
        let ok = ready(f.draft.send(
            Box::new(move |t, ids| {
                *g.borrow_mut() = Some((t, ids));
                Box::pin(async { Ok(()) })
            }),
            false,
        ));
        assert_eq!(ok, Ok(true));
        assert_eq!(
            *got.borrow(),
            Some((
                "a correction".to_string(),
                vec!["first".to_string(), "second".to_string()]
            ))
        );
        assert!(f.draft.state().take_ids.is_empty());

        ready(f.draft.toggle());
        let mut stopping = f.draft.toggle();
        assert!(poll_once(&mut stopping).is_pending());
        f.fake.final_("discard", Some("third"));
        assert_eq!(poll_once(&mut stopping), Poll::Ready(()));
        f.draft.edit(String::new());
        assert!(f.draft.state().take_ids.is_empty());
    }

    #[test]
    fn extra_attachment_sends_without_text() {
        let f = fixture("");
        assert!(!can_send(&f.draft.state(), false));
        assert!(can_send(&f.draft.state(), true));
        let got = Rc::new(Cell::new(false));
        let g = got.clone();
        let r = ready(f.draft.send(
            Box::new(move |t, _| {
                assert_eq!(t, "");
                g.set(true);
                Box::pin(async { Ok(()) })
            }),
            true,
        ));
        assert_eq!(r, Ok(true));
        assert!(got.get());
    }

    #[test]
    fn recording_cap_and_final_timeout_scale_for_long_takes() {
        const { assert!(MAX_RECORDING_MS >= 600_000, "client cap must allow >= 10 min") };
        assert_eq!(final_timeout_ms(0.0), FINAL_TIMEOUT_MIN_MS);
        assert_eq!(final_timeout_ms(-1000.0), FINAL_TIMEOUT_MIN_MS);
        assert_eq!(final_timeout_ms(f64::NAN), FINAL_TIMEOUT_MIN_MS);
        assert_eq!(final_timeout_ms(60_000.0), 75_000);
        assert_eq!(final_timeout_ms(300_000.0), 135_000);
        assert_eq!(final_timeout_ms(600_000.0), 210_000);
        assert_eq!(final_timeout_ms(900_000.0), 285_000);
        assert_eq!(final_timeout_ms(3_600_000.0), FINAL_TIMEOUT_MAX_MS);
    }
}

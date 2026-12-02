//! The boss chat (`chat.tsx`): the user's main way in. Full height on a phone, docked on the
//! right on a desktop.

use super::app::{App, now, with};
use super::attach::{self, Att, chips, file_links, picker, thumbs};
use super::dom::{VNode, h, request_render, when};
use super::sheet::open_sheet;
use super::ui::{ctx_meter, dot, icon};
use super::util::*;
use super::voice::{new_draft, voice_button, voice_status};
use super::{approvals, overview};
use crate::fmt::short_model;
use crate::logic::{act_label, act_run, boss_running, term_href};
use crate::md::md;
use crate::types::{ChatLine, Snapshot};
use crate::voice_draft::VoiceDraft;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, HtmlTextAreaElement};

/// Keep a mid-history scroll position when returning to the chat only if the user scrolled up
/// recently; after this window (tab switch or app resume) the chat defaults back to the bottom.
const KEEP_SCROLL_MS: f64 = 3.0 * 60_000.0;
/// Pixels from the end still treated as pinned to the newest line.
const BOTTOM_SLOP: i32 = 48;

pub struct State {
    draft: VoiceDraft,
    att: Att,
    /// Follow the newest line. True on every page load; only the user scrolling up clears it.
    stick: Rc<Cell<bool>>,
    /// The list's scrollTop at its last scroll event or follow: tells a user scroll up from a
    /// programmatic follow or viewport clamp, and restores recent mid-history positions.
    top: Rc<Cell<i32>>,
    /// Last observed clientHeight/scrollHeight of `.msgs` so viewport growth (keyboard closing,
    /// composer shrinking) clamping scrollTop downward is never mistaken for scrolling up.
    last_ch: Rc<Cell<i32>>,
    last_sh: Rc<Cell<i32>>,
    /// Wall-clock timestamp (`date_now()`) of the last user scroll while away from the bottom.
    scrolled_up_at: Rc<Cell<Option<f64>>>,
    /// Last `(value, clientWidth)` measured for the composer textarea, avoiding forced reflows
    /// (`height: 0px`) on unrelated renders.
    ta_key: Rc<RefCell<(String, i32)>>,
    dragging: bool,
    starting: bool,
    ticker: i32,
    saved: (String, Vec<String>),
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> State {
        let text = ss_get("np-draft").unwrap_or_default();
        let ids: Vec<String> = ss_get("np-draft-takes")
            .and_then(|s| crate::json::from_str::<Vec<crate::json::Value>>(&s).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        State {
            draft: new_draft(text.clone(), ids.clone()),
            att: attach::new_att(),
            stick: Rc::new(Cell::new(true)),
            top: Rc::new(Cell::new(0)),
            last_ch: Rc::new(Cell::new(0)),
            last_sh: Rc::new(Cell::new(0)),
            scrolled_up_at: Rc::new(Cell::new(None)),
            ta_key: Rc::new(RefCell::new((String::new(), 0))),
            dragging: false,
            starting: false,
            ticker: 0,
            saved: (text, ids),
        }
    }
}

impl State {
    /// The composer's attachments and draft (for what another app shares, `share.rs`).
    pub fn composer(&self) -> (Att, VoiceDraft) {
        (self.att.clone(), self.draft.clone())
    }
}

/// Within a few pixels of the end: the newest line is fully visible.
fn at_bottom(el: &Element) -> bool {
    el.scroll_height() - el.scroll_top() - el.client_height() < BOTTOM_SLOP
}

fn scroll_to_bottom(el: &Element, top: &Cell<i32>, last_ch: &Cell<i32>, last_sh: &Cell<i32>) {
    el.set_scroll_top(el.scroll_height());
    top.set(el.scroll_top());
    last_ch.set(el.client_height());
    last_sh.set(el.scroll_height());
}

fn keep_scrolled_up(up_at: &Cell<Option<f64>>) -> bool {
    up_at.get().is_some_and(|t| {
        let age = date_now() - t;
        (0.0..=KEEP_SCROLL_MS).contains(&age)
    })
}

fn pin_bottom(
    stick: &Cell<bool>,
    up_at: &Cell<Option<f64>>,
    top: &Cell<i32>,
    last_ch: &Cell<i32>,
    last_sh: &Cell<i32>,
) {
    stick.set(true);
    up_at.set(None);
    if let Some(el) = doc().query_selector(".view.chat .msgs").ok().flatten() {
        scroll_to_bottom(&el, top, last_ch, last_sh);
    }
}

pub fn on_visibility() {
    if !hidden() {
        let (moved, snap_bottom) = with(|a| {
            let chat_visible = a.wide || a.route == crate::logic::Route::Boss;
            let moved = chat_visible && a.unread.mark_seen();
            let expired = !a.chat.stick.get() && !keep_scrolled_up(&a.chat.scrolled_up_at);
            if expired {
                a.chat.stick.set(true);
                a.chat.scrolled_up_at.set(None);
            }
            (moved, chat_visible && expired)
        });
        if moved {
            ls_set("np-seen", &with(|a| crate::fmt::num(a.unread.seen)));
        }
        if snap_bottom {
            if let Some(el) = doc().query_selector(".view.chat .msgs").ok().flatten() {
                with(|a| scroll_to_bottom(&el, &a.chat.top, &a.chat.last_ch, &a.chat.last_sh));
            }
            request_render();
        }
    }
}

fn line(l: &ChatLine, prev: Option<&ChatLine>, open: &HashSet<&str>, key: String) -> VNode {
    let gap = prev.is_none_or(|p| l.ts - p.ts > 10.0 * 60_000.0 || p.from != l.from);
    if l.from == "act" {
        return h("div")
            .key(key)
            .class("act")
            .child(h("span").class("mono t").txt(clock(l.ts)))
            .child(
                h("span")
                    .txt(l.text.clone())
                    .child(thumbs(l.images.as_ref(), &l.expired, true))
                    .child(file_links(l.files.as_ref(), &l.expired, true)),
            )
            .into();
    }
    if l.from == "user" {
        return h("div")
            .key(key)
            .class(format!("msg user {}", if gap { "gap" } else { "" }))
            .child(thumbs(l.images.as_ref(), &l.expired, false))
            .child(file_links(l.files.as_ref(), &l.expired, false))
            .child(when(!l.text.is_empty(), || {
                h("div").class("bubble").txt(l.text.clone()).into()
            }))
            .child(h("div").class("meta").txt(format!(
                "{}{}{}",
                clock(l.ts),
                if l.via.as_deref() == Some("terminal") {
                    " · typed in the boss terminal"
                } else {
                    ""
                },
                if l.ref_id.is_some() { " · answer" } else { "" }
            )))
            .into();
    }
    let closed = l.ref_id.as_deref().is_some_and(|r| !open.contains(r));
    let about = when(l.worker.is_some() || l.ref_id.is_some(), || {
        h("div")
            .class("about")
            .txt(match (&l.ref_id, closed) {
                (Some(_), true) => "question for you · closed",
                (Some(_), false) => "question for you",
                _ => "",
            })
            .txt(if l.ref_id.is_some() && l.worker.is_some() {
                " · "
            } else {
                ""
            })
            .child(match &l.worker {
                Some(w) => {
                    let w2 = w.clone();
                    h("button")
                        .click(move |_| open_sheet(&w2, false))
                        .txt(w.clone())
                        .into()
                }
                None => VNode::Empty,
            })
            .into()
    });
    h("div")
        .key(key)
        .class(format!(
            "msg boss {} {} {}",
            if gap { "gap" } else { "" },
            if l.ref_id.is_some() { "ask" } else { "" },
            if closed { "closed" } else { "" }
        ))
        .child(about)
        .child(thumbs(l.images.as_ref(), &l.expired, false))
        .child(file_links(l.files.as_ref(), &l.expired, false))
        .child(h("div").class("bubble md").html(md(&l.text)))
        .child(h("div").class("meta").txt(clock(l.ts)))
        .into()
}

/// One line for a run of same-kind activity notes ("ended 60 workers ▸"); tap to list them.
fn act_group(run: &[ChatLine], kids: Vec<VNode>, key: String) -> VNode {
    let label = act_label(run);
    h("details")
        .key(key)
        .class("act-group")
        .child(
            h("summary")
                .class("act")
                .child(h("span").class("mono t").txt(clock(run[0].ts)))
                .child(h("span").txt(label).child(h("span").class("caret").txt(" ▸"))),
        )
        .kids(kids)
        .into()
}

fn thinking(since: f64) -> VNode {
    let s = ((now() - since) / 1000.0).round().max(0.0) as i64;
    let t = if s > 2 {
        format!(
            " · {}",
            if s < 60 {
                format!("{s}s")
            } else {
                format!("{}m {}s", s / 60, s % 60)
            }
        )
    } else {
        String::new()
    };
    h("div")
        .class("thinking")
        .child(
            h("span")
                .class("dots")
                .child(h("i"))
                .child(h("i"))
                .child(h("i")),
        )
        .txt(format!("boss is working{t}"))
        .into()
}

fn composer(a: &mut App, disabled: bool, max: Option<f64>) -> VNode {
    let st = &mut a.chat;
    let (draft, att) = (st.draft.clone(), st.att.clone());
    let (stick, up_at, top, last_ch, last_sh, ta_key) = (
        st.stick.clone(),
        st.scrolled_up_at.clone(),
        st.top.clone(),
        st.last_ch.clone(),
        st.last_sh.clone(),
        st.ta_key.clone(),
    );
    if let Some(m) = max {
        att.borrow_mut().max = m;
    }
    let state = draft.state();
    let busy = state.busy;
    // Persist the draft (sessionStorage) when it changed.
    if st.saved.0 != state.text || st.saved.1 != state.take_ids {
        st.saved = (state.text.clone(), state.take_ids.clone());
        ss_set("np-draft", &state.text);
        ss_set(
            "np-draft-takes",
            &crate::json::json!(state.take_ids).to_string(),
        );
    }
    let touch = media("(pointer: coarse)");
    let send = {
        let (att, draft) = (att.clone(), draft.clone());
        let (stick, up_at, top, last_ch, last_sh) = (
            stick.clone(),
            up_at.clone(),
            top.clone(),
            last_ch.clone(),
            last_sh.clone(),
        );
        move || {
            if !attach::ready(&att, &draft) {
                return;
            }
            // Sending always snaps to the bottom immediately and stays pinned.
            pin_bottom(&stick, &up_at, &top, &last_ch, &last_sh);
            request_render();
            let a2 = att.clone();
            let (st2, up2, t2, ch2, sh2) = (
                stick.clone(),
                up_at.clone(),
                top.clone(),
                last_ch.clone(),
                last_sh.clone(),
            );
            attach::composer_send(&att, &draft, None, move || {
                attach::clear(&a2);
                pin_bottom(&st2, &up2, &t2, &ch2, &sh2);
                if !touch && let Some(t) = doc().query_selector(".composer textarea").ok().flatten()
                {
                    focus(&t);
                }
            });
        }
    };
    let err = att.borrow().err.clone();
    let ready = attach::ready(&att, &draft);
    let [file_input, att_btn] = picker(&att, &draft, busy, true);
    let (s1, s2, d1) = (send.clone(), send, draft.clone());
    h("form")
        .class("composer")
        .on("submit", move |e| {
            e.prevent_default();
            s1();
        })
        .child(when(!err.is_empty(), || {
            h("div").class("err").txt(err.clone()).into()
        }))
        .child(voice_status(&draft, &state, None))
        .child(chips(&att, busy))
        .child(
            h("div")
                .class("row")
                .child(file_input)
                .child(att_btn)
                .child(
                    h("textarea")
                        .attr("rows", "1")
                        .value(state.text.clone())
                        .attr(
                            "placeholder",
                            if disabled {
                                "boss is not running"
                            } else {
                                "Message the boss"
                            },
                        )
                        .attr("enterkeyhint", "send")
                        .readonly(busy)
                        .on("input", move |e| d1.edit(target_value(e)))
                        .on_quiet("paste", attach::paste_handler(att.clone(), draft.clone()))
                        .on_quiet("keydown", move |e| {
                            let Some(k) = e.dyn_ref::<web_sys::KeyboardEvent>() else {
                                return;
                            };
                            if k.key() == "Enter" && !k.shift_key() && !k.is_composing() {
                                e.prevent_default();
                                s2();
                            }
                        })
                        .after({
                            let (ta_key, stick, top, last_ch, last_sh) = (
                                ta_key.clone(),
                                stick.clone(),
                                top.clone(),
                                last_ch.clone(),
                                last_sh.clone(),
                            );
                            move |el| {
                                // Grow with the text, up to 180 px, only when text or width changed
                                // so unrelated renders never shrink-reflow and clamp `.msgs.scrollTop`.
                                let t: &HtmlTextAreaElement = el.unchecked_ref();
                                let key = (t.value(), t.client_width());
                                if *ta_key.borrow() == key {
                                    return;
                                }
                                *ta_key.borrow_mut() = key;
                                let msgs = doc().query_selector(".view.chat .msgs").ok().flatten();
                                let saved_top = msgs.as_ref().map(|m| m.scroll_top());
                                let st = t.style();
                                let _ = st.set_property("height", "0px");
                                let _ = st.set_property(
                                    "height",
                                    &format!("{}px", t.scroll_height().min(180)),
                                );
                                if let Some(m) = msgs {
                                    if stick.get() {
                                        scroll_to_bottom(&m, &top, &last_ch, &last_sh);
                                    } else if let Some(prev) = saved_top {
                                        m.set_scroll_top(prev);
                                        top.set(m.scroll_top());
                                        last_ch.set(m.client_height());
                                        last_sh.set(m.scroll_height());
                                    }
                                }
                            }
                        }),
                )
                .child(voice_button(&draft, &state, busy))
                .child(
                    h("button")
                        .class("sendbtn")
                        .disabled(!ready)
                        .attr("aria-label", "Send")
                        .child(if busy {
                            h("span").class("spin").into()
                        } else {
                            icon("send", 18)
                        }),
                ),
        )
        .into()
}

fn start_boss() {
    with(|a| a.chat.starting = true);
    spawn_local(async {
        let r = api("/api/boss/start", Some(crate::json::json!({}))).await;
        if let Some(e) = error_of(&r) {
            alert(&e);
        }
        timeout(8000, || {
            with(|a| a.chat.starting = false);
            request_render();
        });
    });
}

pub fn view(a: &mut App, s: &Snapshot, docked: bool, questions: bool) -> VNode {
    let running = boss_running(s);
    let b = s.boss.as_ref();
    let open: HashSet<&str> = s.questions.iter().map(|q| q.id.as_str()).collect();
    let stick = a.chat.stick.clone();
    let top = a.chat.top.clone();
    let last_ch = a.chat.last_ch.clone();
    let last_sh = a.chat.last_sh.clone();
    let up_at = a.chat.scrolled_up_at.clone();
    let dragging = a.chat.dragging;
    let working = running && b.is_some_and(|b| b.state == "working");
    // The "boss is working · 12s" counter ticks every second.
    if working && a.chat.ticker == 0 {
        a.chat.ticker = super::app::interval(1000, request_render);
    } else if !working && a.chat.ticker != 0 {
        win().clear_interval_with_handle(a.chat.ticker);
        a.chat.ticker = 0;
    }
    let att = a.chat.att.clone();
    let draft = a.chat.draft.clone();
    // Keys by timestamp (a counter for equal ones), not by index: with a full window every new
    // line shifted all indices and rebuilt every bubble.
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let keys: Vec<String> = s
        .chat
        .iter()
        .map(|l| {
            let ts = crate::fmt::num(l.ts);
            let n = seen.entry(ts.clone()).or_default();
            *n += 1;
            format!("{ts}-{n}")
        })
        .collect();
    let mut lines: Vec<VNode> = Vec::new();
    let mut i = 0;
    while i < s.chat.len() {
        let end = act_run(&s.chat, i);
        if end - i >= 2 {
            let run: Vec<VNode> = (i..end).map(|j| line(&s.chat[j], None, &open, keys[j].clone())).collect();
            lines.push(act_group(&s.chat[i..end], run, format!("{}-g", keys[i])));
        } else {
            lines.push(line(&s.chat[i], if i > 0 { s.chat.get(i - 1) } else { None }, &open, keys[i].clone()));
        }
        i = end.max(i + 1);
    }
    let (st1, top1, ch1, sh1, up1) = (
        stick.clone(),
        top.clone(),
        last_ch.clone(),
        last_sh.clone(),
        up_at.clone(),
    );
    let (st2, top2, ch2, sh2) = (
        stick.clone(),
        top.clone(),
        last_ch.clone(),
        last_sh.clone(),
    );
    let (st3, top3, ch3, sh3, up3) = (
        stick.clone(),
        top.clone(),
        last_ch.clone(),
        last_sh.clone(),
        up_at.clone(),
    );
    let (st4, top4, ch4, sh4, up4) = (
        stick.clone(),
        top.clone(),
        last_ch.clone(),
        last_sh.clone(),
        up_at.clone(),
    );
    let (top_after, ch_after, sh_after) = (top.clone(), last_ch.clone(), last_sh.clone());
    let following = stick.get();
    let starting = a.chat.starting;
    h("div")
        // Keyed: never patched from the overview (or another view) in place, so the list and its
        // follow observer are always mounted fresh when the chat opens.
        .key("chat")
        .class(format!("view chat {} {}", if docked { "docked" } else { "" }, if dragging { "dragging" } else { "" }))
        .on_quiet("dragover", |e| {
            let Some(d) = e.dyn_ref::<web_sys::DragEvent>().and_then(|d| d.data_transfer()) else { return };
            if !d.types().includes(&"Files".into(), 0) {
                return;
            }
            e.prevent_default();
            if !with(|a| std::mem::replace(&mut a.chat.dragging, true)) {
                request_render();
            }
        })
        .on("dragleave", |e| {
            let d = e.dyn_ref::<web_sys::DragEvent>();
            let cur = e.current_target().and_then(|t| t.dyn_into::<web_sys::Node>().ok());
            let rel = d.and_then(|d| d.related_target()).and_then(|t| t.dyn_into::<web_sys::Node>().ok());
            if !cur.is_some_and(|c| c.contains(rel.as_ref())) {
                with(|a| a.chat.dragging = false);
            }
        })
        .on("drop", move |e| {
            with(|a| a.chat.dragging = false);
            let files = attach::files_of_list(e.dyn_ref::<web_sys::DragEvent>().and_then(|d| d.data_transfer()).and_then(|d| d.files()));
            if files.is_empty() {
                return;
            }
            e.prevent_default();
            attach::composer_add(&att, &draft, files);
        })
        .child(
            h("header")
                .class("vh")
                .child(dot(if running { b.map(|b| b.state.as_str()).unwrap_or("idle") } else { "stopped" }, false))
                .child(h("h1").txt("Boss"))
                .child(h("span").class("sub mono").txt(match (running, b) {
                    (true, Some(b)) => format!("{} · {}", short_model(b.model.as_deref()), b.thinking.clone().unwrap_or_default()),
                    _ => "not running".into(),
                }))
                .child(h("span").class("sp"))
                .child(match (running, b) {
                    (true, Some(b)) => ctx_meter(b),
                    _ => VNode::Empty,
                })
                .child(when(s.boss_tmux, || h("a").class("iconbtn").href(term_href("boss")).title("Boss terminal").attr("aria-label", "Boss terminal").child(icon("term", 18)).into()))
                .child(when(!docked, || h("a").class("iconbtn").href("#/settings").attr("aria-label", "Settings").child(icon("gear", 18)).into())),
        )
        .child(
            h("div")
                .class("msgs")
                .on_quiet("scroll", move |e| {
                    if let Some(el) = e.current_target().and_then(|t| t.dyn_into::<Element>().ok()) {
                        // Only a genuine user scroll up clears `stick`: a follow moves down, late
                        // content changes scrollHeight without moving scrollTop, and viewport
                        // growth (keyboard closing, composer shrinking, pinned card closing) clamps
                        // scrollTop down by at most `clamp`.
                        let t = el.scroll_top();
                        let ch = el.client_height();
                        let sh = el.scroll_height();
                        let prev_t = top1.replace(t);
                        let prev_ch = ch1.replace(ch);
                        let prev_sh = sh1.replace(sh);
                        let clamp = (ch - prev_ch).max(0) + (prev_sh - sh).max(0);
                        let user_up = t + clamp < prev_t - 2;
                        let follow = at_bottom(&el) || (st1.get() && !user_up);
                        if follow {
                            up1.set(None);
                        } else if st1.get() || user_up || up1.get().is_none() {
                            up1.set(Some(date_now()));
                        }
                        if st1.replace(follow) != follow {
                            request_render(); // the jump button
                        }
                    }
                })
                .mounted(move |el| {
                    // Re-entering the chat (overview -> Boss, terminal -> Boss): keep a mid-history
                    // spot only if the user scrolled up within the last few minutes; otherwise
                    // default back to the bottom.
                    if !st4.get() && keep_scrolled_up(&up4) {
                        el.set_scroll_top(top4.get());
                        top4.set(el.scroll_top());
                        ch4.set(el.client_height());
                        sh4.set(el.scroll_height());
                    } else {
                        let changed = !st4.replace(true);
                        up4.set(None);
                        scroll_to_bottom(el, &top4, &ch4, &sh4);
                        if changed {
                            request_render();
                        }
                    }
                })
                .after(move |el| {
                    if stick.get() {
                        scroll_to_bottom(el, &top_after, &ch_after, &sh_after);
                    }
                })
                .child(
                    h("div")
                        .class("msgs-in")
                        .mounted(move |el| {
                            // Follow the newest line while at the bottom, whatever changes the
                            // height: a new line, a bubble growing, images and code blocks laying
                            // out late, the composer or keyboard taking space (the list shrinks).
                            let inner = el.clone();
                            let (st, top_ro, ch_ro, sh_ro) =
                                (st2.clone(), top2.clone(), ch2.clone(), sh2.clone());
                            let cb = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
                                if let Some(list) = inner.parent_element().filter(|_| st.get()) {
                                    scroll_to_bottom(&list, &top_ro, &ch_ro, &sh_ro);
                                }
                            });
                            if let Ok(ro) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
                                ro.observe(el);
                                if let Some(list) = el.parent_element() {
                                    ro.observe(&list);
                                }
                            }
                            cb.forget();
                        })
                        .child(when(s.chat.is_empty(), || {
                            h("div")
                                .class("hello")
                                .child(h("h2").txt("Tell the boss what you want done."))
                                .child(h("p").txt("It starts workers, answers their questions and only comes to you for the calls that are yours. Their progress shows on the overview."))
                                .into()
                        }))
                        .kids(lines)
                        .child(when(working, || thinking(b.map(|b| b.updated).unwrap_or(0.0))))
                        .child(when(!running, || {
                            h("div")
                                .class("notice")
                                .txt("The boss is not running.")
                                .child(h("button").class("btn go").disabled(starting).click(|_| start_boss()).txt(if starting { "starting…" } else { "Start boss" }))
                                .into()
                        })),
                )
                .child(when(!following, || {
                    h("button")
                        .class("jump")
                        .attr("aria-label", "Jump to the newest message")
                        .click(move |e| {
                            st3.set(true);
                            up3.set(None);
                            let list = e
                                .current_target()
                                .and_then(|t| t.dyn_into::<Element>().ok())
                                .and_then(|b| b.parent_element());
                            if let Some(list) = list {
                                scroll_to_bottom(&list, &top3, &ch3, &sh3);
                            }
                            request_render();
                        })
                        .child(icon("down", 16))
                        .txt("Newest")
                        .into()
                })),
        )
        .child(when(questions && (!s.questions.is_empty() || s.approvals.as_ref().is_some_and(|x| !x.is_empty())), || {
            h("div").class("pinned").child(approvals::pinned(a, s)).child(overview::questions(a, s, true)).into()
        }))
        .child(composer(a, !running, s.upload_max))
        .into()
}

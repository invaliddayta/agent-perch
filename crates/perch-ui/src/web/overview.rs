//! Overview (`overview.tsx`): subscriptions, what needs the user, every worker at a glance,
//! devices (each device's state, also "unreachable", lives on its own card), and the last 20
//! ended sessions.

use super::app::{App, Instances, S, go, now, with};
use super::dom::{El, VNode, h, request_render, text, when};
use super::sheet::open_sheet;
use super::ui::{chev, dot, icon};
use super::util::*;
use super::voice::{new_draft, voice_button, voice_status};
use super::{approvals, devices, reviews, usage};
use crate::fmt::{ago, money, short_model};
use crate::json::json;
use crate::logic::{ORDER, Shown, color, shown, sorted_workers};
use crate::types::{Question, Snapshot, Status};
use crate::voice_draft::{Phase, VoiceDraft, can_send};
use wasm_bindgen_futures::spawn_local;

pub struct QState {
    draft: VoiceDraft,
    quick_busy: bool,
    err: String,
    typing: bool,
}

const MAX_ENDED: usize = 20;

#[derive(Default)]
pub struct State {
    pub questions: Instances<QState>,
    pub start_text: String,
    pub start_busy: bool,
    pub usage: usage::State,
    pub devices: devices::State,
}

impl State {
    pub fn sweep(&mut self) {
        self.questions.sweep(|q| q.borrow().draft.dispose());
    }
}

// ---------------------------------------------------------------- questions for the user

fn question_card(st: S<QState>, q: &Question, compact: bool, secure: Option<&str>) -> El {
    let (draft, quick_busy, err, typing) = {
        let s = st.borrow();
        (s.draft.clone(), s.quick_busy, s.err.clone(), s.typing)
    };
    let state = draft.state();
    let busy = quick_busy || state.busy;
    let can_quick = !busy && matches!(state.voice.phase, Phase::Idle | Phase::Error);
    let id = q.id.clone();
    // option None: send the typed/dictated draft.
    let submit = {
        let (st, id) = (st.clone(), id.clone());
        move |option: Option<String>| {
            let (st, id) = (st.clone(), id.clone());
            {
                let s = st.borrow();
                if s.quick_busy {
                    return;
                }
                if option.is_some() {
                    let ds = s.draft.state();
                    if ds.busy || !matches!(ds.voice.phase, Phase::Idle | Phase::Error) {
                        return;
                    }
                }
            }
            st.borrow_mut().err.clear();
            let draft = st.borrow().draft.clone();
            if option.is_some() {
                st.borrow_mut().quick_busy = true;
            }
            spawn_local(async move {
                let deliver = |id: String, text: String, take_ids: Vec<String>| async move {
                    let r = api(
                        "/api/answer",
                        Some(json!({ "id": id, "text": text, "takeIds": take_ids })),
                    )
                    .await;
                    error_of(&r).map_or(Ok(()), Err)
                };
                let r = match option {
                    None => {
                        let id2 = id.clone();
                        draft
                            .send(
                                Box::new(move |t, ids| Box::pin(deliver(id2, t, ids))),
                                false,
                            )
                            .await
                            .map(|_| ())
                    }
                    Some(o) => deliver(id, o.trim().to_string(), vec![]).await,
                };
                if let Err(e) = r {
                    let mut s = st.borrow_mut();
                    s.err = e;
                    s.quick_busy = false;
                }
                request_render();
            });
        }
    };
    let opts = q.options.clone().unwrap_or_default();
    let who: VNode = match &q.worker {
        Some(w) => {
            let w2 = w.clone();
            h("button")
                .class("link")
                .click(move |_| open_sheet(&w2, false))
                .txt(w.clone())
                .into()
        }
        None => text("boss"),
    };
    h("div")
        .class(format!(
            "qcard {} {}",
            if busy { "busy" } else { "" },
            if compact { "compact" } else { "" }
        ))
        .child(
            h("div")
                .class("who")
                .child(dot("needs", true))
                .child(who)
                .child(
                    h("span")
                        .class("faint")
                        .txt(format!("asks you · {} ago", ago(q.ts, now()))),
                ),
        )
        .child(h("div").class("q").txt(q.question.clone()))
        .child(match (&q.context, compact) {
            (Some(c), false) if !c.is_empty() => h("div").class("ctx").txt(c.clone()).into(),
            _ => VNode::Empty,
        })
        .child(when(!opts.is_empty(), || {
            h("div")
                .class("opts")
                .kids(opts.iter().enumerate().map(|(i, o)| {
                    let (submit, o2) = (submit.clone(), o.clone());
                    h("button")
                        .class(format!(
                            "btn {} {}",
                            if i == 0 { "go" } else { "" },
                            if compact { "sm" } else { "" }
                        ))
                        .disabled(!can_quick)
                        .click(move |_| submit(Some(o2.clone())))
                        .txt(o.clone())
                }))
                .child(when(!typing, || {
                    let st = st.clone();
                    h("button")
                        .class("btn sm ghost")
                        .click(move |_| st.borrow_mut().typing = true)
                        .txt("Other…")
                        .into()
                }))
                .into()
        }))
        .child(when(typing, || {
            let (d1, s1) = (draft.clone(), submit.clone());
            let mut btn_state = state.clone();
            if quick_busy {
                btn_state.busy = true;
            }
            h("div")
                .class("qtyping")
                .attr("style", "display: contents")
                .child(voice_status(&draft, &state, secure))
                .child(
                    h("form")
                        .class("ans")
                        .on("submit", move |e| {
                            e.prevent_default();
                            s1(None);
                        })
                        .child(
                            h("input")
                                .class("txt")
                                .value(state.text.clone())
                                .readonly(busy)
                                .attr(
                                    "placeholder",
                                    if opts.is_empty() {
                                        "Your answer…"
                                    } else {
                                        "or answer in your words…"
                                    },
                                )
                                .on("input", move |e| d1.edit(target_value(e))),
                        )
                        .child(voice_button(&draft, &btn_state, btn_state.busy))
                        .child(
                            h("button")
                                .class(format!("btn {}", if compact { "sm" } else { "" }))
                                .disabled(busy || !can_send(&state, false))
                                .txt("Send"),
                        ),
                )
                .into()
        }))
        .child(when(!err.is_empty(), || {
            h("div").class("err").txt(err.clone()).into()
        }))
}

pub fn questions(a: &mut App, s: &Snapshot, compact: bool) -> VNode {
    let secure = s.secure_url.clone();
    let cards: Vec<VNode> = s
        .questions
        .iter()
        .map(|q| {
            let key = format!("{}:{}", if compact { "c" } else { "f" }, q.id);
            let st = a.overview.questions.get(&key, || QState {
                draft: new_draft(String::new(), vec![]),
                quick_busy: false,
                err: String::new(),
                typing: !compact || q.options.as_ref().is_none_or(|o| o.is_empty()),
            });
            question_card(st, q, compact, secure.as_deref())
                .key(q.id.clone())
                .into()
        })
        .collect();
    h("div").class("questions").kids(cards).into()
}

pub fn questions_for_worker(a: &mut App, s: &Snapshot, worker: &str) -> VNode {
    let matching: Vec<&Question> = s
        .questions
        .iter()
        .filter(|q| q.worker.as_deref() == Some(worker))
        .collect();
    if matching.is_empty() {
        return VNode::Empty;
    }
    let secure = s.secure_url.clone();
    let cards: Vec<VNode> = matching
        .into_iter()
        .map(|q| {
            let key = format!("s:{}", q.id);
            let st = a.overview.questions.get(&key, || QState {
                draft: new_draft(String::new(), vec![]),
                quick_busy: false,
                err: String::new(),
                typing: q.options.as_ref().is_none_or(|o| o.is_empty()),
            });
            question_card(st, q, true, secure.as_deref())
                .key(q.id.clone())
                .into()
        })
        .collect();
    h("div").class("questions sheet-qs").kids(cards).into()
}

// ---------------------------------------------------------------- summary

fn summary(s: &Snapshot, w: &[&Status]) -> VNode {
    let mut counts: Vec<(Shown, usize)> = Vec::new();
    for x in w {
        let k = shown(s, x);
        match counts.iter_mut().find(|(c, _)| *c == k) {
            Some((_, n)) => *n += 1,
            None => counts.push((k, 1)),
        }
    }
    let spend = s.spend.as_ref();
    let amount = spend
        .and_then(|sp| sp.usd)
        .map(money)
        .unwrap_or_else(|| "—".into());
    let p = |t: String| -> VNode { h("p").txt(t).into() };
    let pl = |n: f64, one: &str, many: &str| {
        if n == 1.0 {
            one.to_string()
        } else {
            many.to_string()
        }
    };
    h("section")
        .class("summary")
        .child(
            h("div").class("counts").kids(ORDER.iter().filter_map(|k| {
                let n = counts.iter().find(|(c, _)| c == k)?.1;
                Some(h("div").class("count").style(format!("--c: {}", color(k.key()))).child(h("b").class("mono").txt(n.to_string())).child(h("span").txt(k.label())))
            })),
        )
        .child(match spend {
            None => VNode::Empty,
            Some(sp) => {
                let n = crate::fmt::num;
                h("details")
                    .class("summary-spend")
                    .child(
                        h("summary")
                            .class("mono")
                            .attr("aria-label", format!("Overall Perch spend estimate: {}", if sp.usd.is_none() { "not yet available".to_string() } else { amount.clone() }))
                            .txt(amount.clone()),
                    )
                    .child(
                        h("div")
                            .class("spend-details")
                            .child(h("strong").txt("Estimated Perch usage (USD)"))
                            .child(p("Includes the boss and retained workers (including archived workers and other devices), linked subagents, and saved compaction and cache-warming calls.".into()))
                            .child(p("Not a bill. Excludes standalone Pi, subscription fees, and usage with missing, deleted, or expired records. Child discovery searches only managed locations; saved records beside adopted sessions or in custom locations can be excluded.".into()))
                            .child(when(sp.index == "scanning", || p("Session scan in progress. No estimate is available for this session list yet.".into())))
                            .child(when(sp.index == "unavailable", || p("Session scan unavailable. Any displayed amount is from the last successful scan of this session list.".into())))
                            .child(when(sp.index == "stale", || p("The last session scan is more than a minute old. This amount may be out of date.".into())))
                            .child(when(sp.mirrors > 0.0, || p(format!("Partial coverage: {} {} last-synced node data. Earlier entries may be out of date even on connected nodes.", n(sp.mirrors), pl(sp.mirrors, "worker uses", "workers use")))))
                            .child(when(sp.pending > 0.0, || p(format!("{} {} an incomplete last entry.", n(sp.pending), pl(sp.pending, "session log has", "session logs have")))))
                            .child(when(sp.stale_inputs > 0.0, || p(format!("Using previously scanned entries from {} {} that could not be refreshed.", n(sp.stale_inputs), pl(sp.stale_inputs, "log", "logs")))))
                            .child(when(sp.missing > 0.0, || p(format!("{} tracked {} could not be read, priced, or attributed safely.", n(sp.missing), pl(sp.missing, "record or folder", "records or folders")))))
                            .child(when(sp.offline > 0.0, || p(format!("Using last synced costs for {} offline {}.", n(sp.offline), pl(sp.offline, "session", "sessions"))))),
                    )
                    .into()
            }
        })
        .into()
}

// ---------------------------------------------------------------- worker cards

/// Compact tap-to-expand worker card: name + milestone progress (e.g. 4/8 bar).
/// Tapping opens the worker detail sheet (`sheet.rs`) with headline, model, identity, node,
/// cost, questions, brief, and actions.
fn card(s: &Snapshot, w: &Status) -> VNode {
    let st = shown(s, w);
    let n = w.milestones.len();
    let at = w.completed.min(n);
    let live = matches!(st, Shown::Working | Shown::Asking);
    let name = w.name.clone();
    let prog = if n > 0 {
        format!("{at}/{n}")
    } else {
        st.label().to_string()
    };
    h("button")
        .key(w.name.clone())
        .typ("button")
        .class(format!("card st-{}", st.key()))
        .style(format!("--c: {}", color(st.key())))
        .click(move |_| open_sheet(&name, false))
        .child(
            h("div")
                .class("r1")
                .child(dot(st.key(), st == Shown::Needs))
                .child(h("span").class("name").txt(w.name.clone()))
                .child(h("span").class("wprog mono").txt(prog)),
        )
        .child(if n > 0 {
            h("div")
                .class("ms")
                .kids(w.milestones.iter().enumerate().map(|(k, m)| {
                    h("i").title(m.clone()).class(if k < at {
                        "d"
                    } else if k == at && live {
                        "a"
                    } else {
                        ""
                    })
                }))
        } else {
            h("div")
                .class("ms ms-flat")
                .child(h("i").class(if st == Shown::Done {
                    "d"
                } else if live {
                    "a"
                } else {
                    ""
                }))
        })
        .into()
}

// ---------------------------------------------------------------- empty state

fn start(a: &App) -> VNode {
    let text_v = a.overview.start_text.clone();
    let busy = a.overview.start_busy;
    let send = || {
        let t = with(|a| a.overview.start_text.trim().to_string());
        if t.is_empty() {
            return;
        }
        with(|a| a.overview.start_busy = true);
        spawn_local(async move {
            let r = api("/api/chat", Some(json!({ "text": t }))).await;
            with(|a| a.overview.start_busy = false);
            request_render();
            if let Some(e) = error_of(&r) {
                return alert(&e);
            }
            with(|a| a.overview.start_text.clear());
            go("#/boss");
        });
    };
    h("section")
        .class("start")
        .child(h("h2").txt("Nothing is running."))
        .child(h("p").txt("Tell the boss what should get done. It starts workers and keeps them going; you'll see them here."))
        .child(
            h("form")
                .on("submit", move |e| {
                    e.prevent_default();
                    send();
                })
                .child(
                    h("textarea")
                        .class("txt")
                        .attr("rows", "3")
                        .value(text_v.clone())
                        .attr("placeholder", "e.g. Add a dark mode to ~/src/site and check it on a phone")
                        .on("input", |e| {
                            let v = target_value(e);
                            with(|a| a.overview.start_text = v);
                        }),
                )
                .child(h("button").class("btn go").disabled(busy || text_v.trim().is_empty()).txt("Send to boss")),
        )
        .into()
}

// ---------------------------------------------------------------- ended workers

fn end_row(w: &Status) -> VNode {
    let name = w.name.clone();
    h("button")
        .key(w.name.clone())
        .class("endrow")
        .click(move |_| open_sheet(&name, false))
        .child(h("b").txt(w.name.clone()))
        .child(h("span").class("faint hl").txt(w.headline.clone()))
        .child(h("span").class("mono faint").txt(ago(w.updated, now())))
        .child(
            h("span")
                .class("mono faint mdl")
                .txt(short_model(w.model.as_deref())),
        )
        .child(chev())
        .into()
}

// ---------------------------------------------------------------- view

pub fn view(a: &mut App, s: &Snapshot, desk: bool) -> VNode {
    let all = sorted_workers(s);
    let live: Vec<&Status> = all
        .iter()
        .copied()
        .filter(|w| w.state != "stopped")
        .collect();
    let mut ended: Vec<&Status> = all
        .iter()
        .copied()
        .filter(|w| w.state == "stopped" && w.routine != Some(true))
        .collect();
    ended.sort_by(|a, b| {
        b.updated
            .partial_cmp(&a.updated)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ended.truncate(MAX_ENDED);
    let needs = !s.questions.is_empty() || s.approvals.as_ref().is_some_and(|x| !x.is_empty());
    let has_workers = !live.is_empty() || !ended.is_empty();
    let devices_el = devices::view(s);
    h("div")
        .class("view overview")
        .child(
            h("header")
                .class("vh")
                .child(h("h1").txt("Overview"))
                .child(h("span").class("sp"))
                .child(when(!desk, || {
                    h("a")
                        .class("iconbtn")
                        .href("#/settings")
                        .attr("aria-label", "Settings")
                        .child(icon("gear", 18))
                        .into()
                })),
        )
        .child(
            h("div")
                .class("pad")
                .child(usage::view(a, s))
                .child(reviews::view(a, s))
                .child(when(needs, || {
                    h("section")
                        .child(h("h3").class("sh").txt("Needs you"))
                        .child(approvals::cards(a, s, false))
                        .child(questions(a, s, false))
                        .into()
                }))
                .child(if has_workers {
                    h("section")
                        .class("workers-sec")
                        .child(h("h3").class("sh").txt("Workers"))
                        .child(summary(s, if live.is_empty() { &ended } else { &live }))
                        .child(when(!live.is_empty(), || {
                            h("div")
                                .class("cards")
                                .kids(live.iter().map(|x| card(s, x)))
                                .into()
                        }))
                        .into()
                } else {
                    start(a)
                })
                .child(devices_el)
                .child(when(!ended.is_empty(), || {
                    h("section")
                        .child(h("h3").class("sh").txt("Ended"))
                        .child(
                            h("div")
                                .class("list ended")
                                .kids(ended.iter().map(|x| end_row(x))),
                        )
                        .into()
                })),
        )
        .into()
}

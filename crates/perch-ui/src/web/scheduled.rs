//! Scheduled view (`#/scheduled`): compact one-line cards split into Recurring (`perch every`)
//! and One-off (`perch at`) sections. Tapping a card opens a detail sheet with target, spec,
//! brief/message, last run, next runs, Run now, and Cancel. Tab badge shows only new recurring
//! entries created since the user last visited the Scheduled tab.

use super::app::{App, now, with};
use super::dom::{VNode, h, request_render, when};
use super::ui::{chev, icon, sheet};
use super::util::*;
use crate::fmt::{ago, left};
use crate::types::{ScheduleEntry, ScheduleFireResult, Snapshot};
use std::collections::HashSet;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

const DAY_MS: f64 = 24.0 * 3_600_000.0;
const IMMINENT_MS: f64 = 15.0 * 60_000.0;
const SEEN_KEY: &str = "perch-sched-seen";

#[derive(Default)]
pub struct State {
    pub selected: Option<String>,
    pub seen_recurring: Option<f64>,
    cancelling: HashSet<String>,
    running: HashSet<String>,
    run_msg: Option<(String, bool, String)>,
    err: String,
}

impl State {
    pub fn init() -> Self {
        let seen_recurring = ls_get(SEEN_KEY).and_then(|s| crate::fmt::parse_num(&s));
        Self {
            seen_recurring,
            ..Default::default()
        }
    }
}

pub fn close() {
    with(|a| {
        a.scheduled.selected = None;
        a.scheduled.err.clear();
    });
    request_render();
}

fn open(id: String) {
    with(|a| {
        a.scheduled.selected = Some(id);
        a.scheduled.err.clear();
    });
    request_render();
}

/// Sync the last-seen recurring timestamp with localStorage.
/// - On first snapshot with no saved marker: initializes to the current max recurring `created_at`
///   so existing schedules do not generate a notification badge.
/// - Whenever the Scheduled tab is visible: advances the marker to clear any new-recurring badge.
pub fn sync_seen(a: &mut App, s: &Snapshot, visible: bool) {
    let Some(entries) = s.schedules.as_deref() else {
        return;
    };
    let max_rec = entries
        .iter()
        .filter(|e| e.enabled && e.every.is_some())
        .map(|e| e.created_at)
        .fold(0.0_f64, f64::max);
    // Re-read in case another tab or test updated localStorage.
    if let Some(stored) = ls_get(SEEN_KEY).and_then(|v| crate::fmt::parse_num(&v)) {
        a.scheduled.seen_recurring = Some(stored);
    }
    match a.scheduled.seen_recurring {
        None => {
            a.scheduled.seen_recurring = Some(max_rec);
            ls_set(SEEN_KEY, &crate::fmt::num(max_rec));
        }
        Some(cur) if visible && max_rec > cur => {
            a.scheduled.seen_recurring = Some(max_rec);
            ls_set(SEEN_KEY, &crate::fmt::num(max_rec));
        }
        _ => {}
    }
}

/// Count of newly created recurring entries since the user last visited the Scheduled tab.
/// Always 0 while viewing the Scheduled tab; one-off entries never trigger a badge.
pub fn badge_count(a: &App, s: &Snapshot, on_scheduled: bool) -> usize {
    if on_scheduled {
        return 0;
    }
    let Some(seen) = a.scheduled.seen_recurring else {
        return 0;
    };
    s.schedules
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|e| e.enabled && e.every.is_some() && e.created_at > seen)
        .count()
}

fn display_name(e: &ScheduleEntry) -> &str {
    e.label
        .as_deref()
        .filter(|l| !l.trim().is_empty())
        .unwrap_or(&e.id)
}

fn fmt_when(ts: f64, now_ms: f64) -> String {
    let d = js_sys::Date::new(&JsValue::from_f64(ts));
    let n = js_sys::Date::new(&JsValue::from_f64(now_ms));
    let hh = d.get_hours();
    let mm = d.get_minutes();
    let dd = d.get_date();
    let mo = d.get_month() + 1;
    let same_day = d.get_full_year() == n.get_full_year()
        && d.get_month() == n.get_month()
        && dd == n.get_date();
    let tom = js_sys::Date::new(&JsValue::from_f64(now_ms + DAY_MS));
    let is_tomorrow = d.get_full_year() == tom.get_full_year()
        && d.get_month() == tom.get_month()
        && dd == tom.get_date();
    if same_day {
        format!("Today {hh:02}:{mm:02}")
    } else if is_tomorrow {
        format!("Tomorrow {hh:02}:{mm:02}")
    } else {
        format!("{dd:02}.{mo:02}. {hh:02}:{mm:02}")
    }
}

fn fmt_when_with_rel(ts: f64, now_ms: f64) -> String {
    let rel = if ts <= now_ms {
        "due now".into()
    } else {
        format!("in {}", left(ts, now_ms))
    };
    format!("{} · {rel}", fmt_when(ts, now_ms))
}

fn kind_badge(e: &ScheduleEntry) -> &'static str {
    if e.kind == "spawn" {
        "spawn"
    } else if e.every.is_some() {
        "recurring"
    } else {
        "one-off"
    }
}

fn cancel(id: String) {
    with(|a| {
        a.scheduled.cancelling.insert(id.clone());
        a.scheduled.err.clear();
    });
    request_render();
    spawn_local(async move {
        let r = api("/api/schedules/cancel", Some(crate::json::json!({ "id": id }))).await;
        with(|a| {
            a.scheduled.cancelling.remove(&id);
            if let Some(e) = error_of(&r) {
                a.scheduled.err = e;
            } else if a.scheduled.selected.as_deref() == Some(id.as_str()) {
                a.scheduled.selected = None;
            }
        });
        request_render();
    });
}

fn run_now(id: String) {
    with(|a| {
        a.scheduled.running.insert(id.clone());
        a.scheduled.err.clear();
        a.scheduled.run_msg = None;
    });
    request_render();
    spawn_local(async move {
        let r = api("/api/schedules/run", Some(crate::json::json!({ "id": id }))).await;
        with(|a| {
            a.scheduled.running.remove(&id);
            if let Some(e) = error_of(&r) {
                a.scheduled.err = e;
            } else {
                let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                let detail = r
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .unwrap_or("triggered")
                    .to_string();
                a.scheduled.run_msg = Some((id, ok, detail));
            }
        });
        request_render();
    });
}

fn sched_icon(e: &ScheduleEntry, size: u32) -> VNode {
    icon(if e.every.is_some() { "refresh" } else { "clock" }, size)
}

fn card(a: &App, e: &ScheduleEntry, now_ms: f64, soon: bool) -> VNode {
    let busy = a.scheduled.cancelling.contains(&e.id) || a.scheduled.running.contains(&e.id);
    let failed = e.last_fire.as_ref().is_some_and(|f| !f.ok && !f.skipped);
    let time_text = match e.next_fire {
        Some(t) if e.enabled => fmt_when(t, now_ms),
        _ => "—".into(),
    };
    let id_open = e.id.clone();
    h("button")
        .key(e.id.clone())
        .typ("button")
        .attr("data-id", e.id.clone())
        .class(format!(
            "scard {}{}{}",
            if soon { "soon " } else { "" },
            if failed { "fail " } else { "" },
            if busy { "busy" } else { "" }
        ))
        .click(move |_| open(id_open.clone()))
        .child(
            h("span")
                .class("stime-pill mono")
                .child(h("span").class("sico").child(sched_icon(e, 13)))
                .child(h("span").class("stime").txt(time_text)),
        )
        .child(h("span").class("sname").txt(display_name(e).to_string()))
        .child(chev())
        .into()
}

fn last_fire_block(f: &ScheduleFireResult, fire_count: f64, now_ms: f64) -> VNode {
    let (cls, status) = if !f.ok && !f.skipped {
        ("fail", "Failed")
    } else if f.skipped {
        ("skip", "Skipped")
    } else {
        ("ok", "Fired")
    };
    let late = f
        .late_ms
        .filter(|&ms| ms >= 60_000.0)
        .map(|ms| format!(" (late {}m)", (ms / 60_000.0).round() as i64))
        .unwrap_or_default();
    let count_note = if fire_count > 1.0 {
        format!(" · {} runs total", fire_count as u64)
    } else {
        String::new()
    };
    h("div")
        .class(format!("sdet-last {cls}"))
        .child(h("div").txt(format!(
            "{status} {} ago ({}){late}{count_note}",
            ago(f.at, now_ms),
            fmt_when(f.at, now_ms)
        )))
        .child(when(!f.detail.is_empty(), || {
            h("div").class("sdet-detail").txt(f.detail.clone()).into()
        }))
        .into()
}

fn det_row(label: &str, value: VNode) -> VNode {
    h("div")
        .class("sdet-row")
        .child(h("div").class("sdet-k").txt(label))
        .child(h("div").class("sdet-v").child(value))
        .into()
}

pub fn sheet_view(a: &App, s: &Snapshot) -> VNode {
    let Some(sel_id) = a.scheduled.selected.as_deref() else {
        return VNode::Empty;
    };
    let Some(e) = s
        .schedules
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .find(|x| x.id == sel_id)
    else {
        return VNode::Empty;
    };
    let now_ms = now();
    let soon = e.enabled && e.next_fire.is_some_and(|t| t <= now_ms + IMMINENT_MS);
    let failed = e.last_fire.as_ref().is_some_and(|f| !f.ok && !f.skipped);
    let running = a.scheduled.running.contains(&e.id);
    let cancelling = a.scheduled.cancelling.contains(&e.id);
    let title = display_name(e);
    let show_id = title != e.id;

    let mut target_bits = vec![e.target.clone()];
    if let Some(sp) = &e.spawn {
        if let Some(node) = &sp.node {
            target_bits.push(format!("node:{node}"));
        }
        if let Some(id) = &sp.identity {
            target_bits.push(format!("id:{id}"));
        }
        if let Some(m) = &sp.model {
            target_bits.push(m.clone());
        }
        if let Some(t) = &sp.thinking {
            target_bits.push(format!("thinking:{t}"));
        }
        if let Some(k) = sp.keep_runs {
            target_bits.push(format!("keep:{k}"));
        }
        if sp.gpu {
            target_bits.push("gpu".into());
        }
        if let Some(qh) = &sp.quiet_hours
            && !qh.is_empty()
        {
            target_bits.push(format!("quiet:{qh}"));
        }
    }

    let spec_text = if let Some(ev) = &e.every {
        format!("{ev}{}", if e.catch_up { "" } else { " · no catch-up" })
    } else if let Some(at) = e.at {
        format!("One-off · {}", fmt_when(at, now_ms))
    } else {
        "One-off".into()
    };

    let runs: Vec<f64> = match e.next_runs.as_deref() {
        Some(list) if !list.is_empty() => list.to_vec(),
        _ => e.next_fire.into_iter().collect(),
    };
    let next_runs_node: VNode = if runs.is_empty() || !e.enabled {
        h("span").class("faint").txt("None (completed)").into()
    } else {
        h("ul")
            .class("sdet-runs")
            .kids(runs.iter().enumerate().map(|(i, &ts)| {
                h("li")
                    .class(if i == 0 && soon { "soon" } else { "" })
                    .txt(fmt_when_with_rel(ts, now_ms))
            }))
            .into()
    };

    let last_node: VNode = match &e.last_fire {
        Some(f) => last_fire_block(f, e.fire_count, now_ms),
        None => h("span").class("faint").txt("Not fired yet").into(),
    };

    let run_feedback = a
        .scheduled
        .run_msg
        .as_ref()
        .filter(|(id, _, _)| id == &e.id)
        .map(|(_, ok, detail)| (*ok, detail.clone()));
    let err = a.scheduled.err.clone();
    let id_run = e.id.clone();
    let id_cancel = e.id.clone();

    sheet(
        "sched-sheet",
        title.to_string(),
        close,
        vec![
            h("span")
                .class(if failed { "sico fail" } else { "sico" })
                .child(sched_icon(e, 16))
                .into(),
            h("h2").txt(title.to_string()).into(),
            h("span").class("chip skind").txt(kind_badge(e)).into(),
            when(failed, || {
                h("span").class("chip sfail-chip").txt("last failed").into()
            }),
        ],
        |el| {
            el.child(when(show_id, || {
                h("div").class("faint mono sdet-id").txt(e.id.clone()).into()
            }))
            .child(
                h("div")
                    .class("sdet")
                    .child(det_row(
                        "Target",
                        h("span").class("mono").txt(target_bits.join(" · ")).into(),
                    ))
                    .child(det_row(
                        "Schedule",
                        h("span").class("mono").txt(spec_text).into(),
                    ))
                    .child(det_row("Next runs", next_runs_node))
                    .child(match &e.spawn {
                        Some(sp) => det_row(
                            "Brief",
                            h("span").class("mono sdet-path").txt(sp.brief.clone()).into(),
                        ),
                        None => VNode::Empty,
                    })
                    .child(when(!e.message.is_empty(), || {
                        det_row(
                            if e.spawn.is_some() { "Description" } else { "Message" },
                            h("div").class("sdet-msg").txt(e.message.clone()).into(),
                        )
                    }))
                    .child(det_row("Last run", last_node)),
            )
            .child(match run_feedback {
                Some((ok, detail)) => h("div")
                    .class(if ok { "srun-msg ok" } else { "srun-msg fail" })
                    .txt(format!(
                        "{}: {detail}",
                        if ok { "Run triggered" } else { "Run failed" }
                    ))
                    .into(),
                None => VNode::Empty,
            })
            .child(when(!err.is_empty(), || {
                h("div").class("serr").txt(err.clone()).into()
            }))
            .child(
                h("div")
                    .class("acts")
                    .child(
                        h("button")
                            .typ("button")
                            .class("btn")
                            .disabled(running || cancelling)
                            .txt(if running { "Running…" } else { "Run now" })
                            .click(move |_| run_now(id_run.clone())),
                    )
                    .child(
                        h("button")
                            .typ("button")
                            .class("btn ghost danger")
                            .disabled(running || cancelling)
                            .txt(if cancelling { "Cancelling…" } else { "Cancel" })
                            .click(move |_| cancel(id_cancel.clone())),
                    ),
            )
        },
    )
}

pub fn view(a: &App, s: &Snapshot) -> VNode {
    let now_ms = now();
    let entries = s.schedules.as_deref().unwrap_or(&[]);
    let mut recurring = Vec::new();
    let mut one_off = Vec::new();
    for e in entries {
        if !e.enabled {
            continue;
        }
        if e.every.is_some() {
            recurring.push(e);
        } else {
            one_off.push(e);
        }
    }
    let has_upcoming = !recurring.is_empty() || !one_off.is_empty();
    let by_next = |x: &&ScheduleEntry, y: &&ScheduleEntry| {
        let tx = x.next_fire.unwrap_or(f64::INFINITY);
        let ty = y.next_fire.unwrap_or(f64::INFINITY);
        tx.total_cmp(&ty)
    };
    recurring.sort_by(by_next);
    one_off.sort_by(by_next);
    let is_soon =
        |e: &ScheduleEntry| e.enabled && e.next_fire.is_some_and(|t| t <= now_ms + IMMINENT_MS);
    let sec = |title: &str, items: Vec<&ScheduleEntry>, empty_msg: &str| -> VNode {
        if items.is_empty() {
            return h("section")
                .class("ssec")
                .child(h("h3").class("sh").txt(title))
                .child(h("div").class("sempty faint").txt(empty_msg))
                .into();
        }
        h("section")
            .class("ssec")
            .child(h("h3").class("sh").txt(title))
            .child(
                h("div")
                    .class("list")
                    .kids(items.iter().map(|e| card(a, e, now_ms, is_soon(e)))),
            )
            .into()
    };
    let err = a.scheduled.err.clone();
    h("div")
        .class("view scheduled-view")
        .child(
            h("header")
                .class("vh")
                .child(h("h1").txt("Scheduled"))
                .child(h("span").class("sp"))
                .child(
                    h("a")
                        .class("iconbtn")
                        .href("#/settings")
                        .attr("aria-label", "Settings")
                        .child(icon("gear", 18)),
                ),
        )
        .child(
            h("div")
                .class("pad")
                .child(when(!err.is_empty() && a.scheduled.selected.is_none(), || {
                    h("div").class("serr").txt(err.clone()).into()
                }))
                .child(when(!has_upcoming, || {
                    h("div")
                        .class("empty")
                        .child(icon("clock", 34))
                        .child(h("h2").txt("Nothing scheduled"))
                        .child(
                            h("p")
                                .txt("Schedule reminders with `perch at`, recurring jobs with `perch every`, or the `schedule` tool."),
                        )
                        .into()
                }))
                .child(when(has_upcoming, || {
                    h("div")
                        .child(sec("Recurring", recurring.clone(), "No recurring schedules."))
                        .child(sec("One-off", one_off.clone(), "No one-off jobs."))
                        .into()
                })),
        )
        .into()
}

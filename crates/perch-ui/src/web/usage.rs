//! Subscription usage on the overview (`usage.tsx`): compact grid cards showing name and, side
//! by side, each window's percentage, reset and bar. Tapping a card opens a detail sheet (same
//! pattern as Scheduled/Workers) with plan, full reset times, model breakdowns, last reading,
//! and refresh.

use super::app::{App, now, with};
use super::dom::{VNode, h, request_render, when};
use super::ui::{dot, icon, meter, sheet};
use super::util::api;
use crate::fmt::{
    exact_reset_text, js_round, local_hm, local_read_time, num, percent_text, reset_text,
    short_reset_text, usage_level,
};
use crate::types::{Snapshot, Subscription, UsageWindow};
use wasm_bindgen_futures::spawn_local;

#[derive(Default)]
pub struct State {
    pub selected: Option<String>,
    busy: bool,
}

pub fn close() {
    with(|a| a.overview.usage.selected = None);
    request_render();
}

fn open(id: String) {
    with(|a| a.overview.usage.selected = Some(id));
    request_render();
}

fn trigger_refresh() {
    with(|a| a.overview.usage.busy = true);
    request_render();
    spawn_local(async {
        api("/api/usage/refresh", Some(crate::json::json!({}))).await;
        with(|a| a.overview.usage.busy = false);
        request_render();
    });
}

fn pct_label(p: Option<f64>, precise: bool) -> String {
    match p {
        None => "–".to_string(),
        Some(p) if precise => percent_text(p),
        Some(p) => format!("{}%", num(js_round(p))),
    }
}

/// One window on the card: percentage and when it resets (the time within a day, else the
/// date) over the meter. The window label (`5 h`, `Week`, `Used`) and the full reset time live
/// in the detail sheet, the aria-label and the tooltip.
fn compact_bar(k: &str, w: Option<&UsageWindow>, precise: bool) -> VNode {
    let p = w.and_then(|w| w.percent);
    let at = w.and_then(|w| w.resets_at);
    let exact = if p.is_none() {
        String::new()
    } else {
        short_reset_text(at, now())
    };
    h("div")
        .class(format!("ubar {}", usage_level(p)))
        .attr("aria-label", k)
        .child(
            h("div")
                .class("ubar-top")
                .child(h("span").class("v mono").txt(pct_label(p, precise)))
                .child(
                    h("span")
                        .class("r")
                        .attr_if(
                            at.is_some_and(|a| a != 0.0),
                            "title",
                            format!("Resets {}", local_read_time(at.unwrap_or(0.0))),
                        )
                        .txt(exact),
                ),
        )
        .child(meter(p.unwrap_or(0.0)))
        .into()
}

/// Full bar row inside the expanded detail sheet.
fn detail_bar(k: &str, w: Option<&UsageWindow>, precise: bool) -> VNode {
    let p = w.and_then(|w| w.percent);
    let at = w.and_then(|w| w.resets_at);
    let now_ms = now();
    let reset = match at.filter(|a| *a != 0.0) {
        Some(a) if p.is_some() => {
            let rel = reset_text(Some(a), now_ms);
            let abs = local_read_time(a);
            if rel.is_empty() {
                abs
            } else {
                format!("{abs} · {rel}")
            }
        }
        _ => String::new(),
    };
    h("div")
        .class(format!("udet-bar {}", usage_level(p)))
        .child(
            h("div")
                .class("udet-bar-top")
                .child(h("span").class("k").txt(k))
                .child(h("span").class("v mono").txt(pct_label(p, precise)))
                .child(h("span").class("r faint").txt(reset)),
        )
        .child(meter(p.unwrap_or(0.0)))
        .into()
}

fn note(u: &Subscription) -> String {
    let last = u
        .at
        .filter(|a| *a != 0.0)
        .map(|a| format!("last reading {}", local_hm(a)))
        .unwrap_or_default();
    let tail = if last.is_empty() {
        String::new()
    } else {
        format!(" · {last}")
    };
    match u.status.as_str() {
        "expired" => format!("token expired, renews on the next pi use{tail}"),
        "unavailable" => format!(
            "unavailable{}{tail}",
            u.error
                .as_ref()
                .filter(|e| !e.is_empty())
                .map(|e| format!(" ({e})"))
                .unwrap_or_default()
        ),
        "loading" => "reading…".into(),
        _ => String::new(),
    }
}

fn sub(u: &Subscription) -> VNode {
    let n = note(u);
    let mistral = u.id == "mistral";
    let limit = u.limit_reached.unwrap_or(false) && u.status == "ok";
    let id = u.id.clone();
    let has_at = u.at.is_some_and(|a| a != 0.0);
    h("button")
        .key(u.id.clone())
        .typ("button")
        .attr("data-id", u.id.clone())
        .click(move |_| open(id.clone()))
        .class(format!(
            "usub {} {}",
            if u.status != "ok" { "stale" } else { "" },
            if limit { "limit" } else { "" }
        ))
        .child(
            h("div")
                .class("uh")
                .child(h("b").txt(u.name.clone()))
                .child(h("span").class("sp"))
                .child(when(!n.is_empty(), || {
                    h("span")
                        .class("utag ustate")
                        .title(n.clone())
                        .txt(if u.status == "loading" {
                            "Reading…".to_string()
                        } else if has_at {
                            "Stale".into()
                        } else {
                            u.status.clone()
                        })
                        .into()
                }))
        )
        .child(
            h("div")
                .class("ubars")
                .attr_if(mistral, "aria-label", "Vibe Code allowance")
                .kids(if mistral {
                    vec![compact_bar("Used", u.allowance.as_ref(), true)]
                } else {
                    vec![
                        compact_bar("5 h", u.five_hour.as_ref(), false),
                        compact_bar("Week", u.week.as_ref(), false),
                    ]
                }),
        )
        .into()
}

pub fn sheet_view(a: &App, s: &Snapshot) -> VNode {
    let Some(sel_id) = a.overview.usage.selected.as_deref() else {
        return VNode::Empty;
    };
    let Some(u) = s
        .usage
        .iter()
        .flatten()
        .find(|x| x.id == sel_id && x.status != "none")
    else {
        return VNode::Empty;
    };
    let n = note(u);
    let mistral = u.id == "mistral";
    let limit = u.limit_reached.unwrap_or(false) && u.status == "ok";
    let has_at = u.at.is_some_and(|a| a != 0.0);
    let busy = a.overview.usage.busy;
    let dot_state = if limit || u.status == "unavailable" || u.status == "expired" {
        "error"
    } else if u.status != "ok" {
        "needs"
    } else {
        "working"
    };
    sheet(
        "usage-sheet",
        u.name.clone(),
        close,
        vec![
            dot(dot_state, false),
            h("h2").txt(u.name.clone()).into(),
            match &u.plan {
                Some(p) if !p.is_empty() => {
                    h("span").class("chip").txt(p.clone()).into()
                }
                _ => VNode::Empty,
            },
        ],
        |el| {
            el.child(when(limit, || {
                h("div")
                    .class("serr")
                    .txt(if mistral {
                        "Allowance used"
                    } else {
                        "Limit reached"
                    })
                    .into()
            }))
            .child(when(!n.is_empty(), || {
                h("div").class("unote").txt(n.clone()).into()
            }))
            .child(
                h("div")
                    .class("sdet")
                    .child(
                        h("div")
                            .class("sdet-row")
                            .child(h("div").class("sdet-k").txt(if mistral {
                                "Allowance"
                            } else {
                                "Usage"
                            }))
                            .child(h("div").class("udet-bars").kids(if mistral {
                                vec![detail_bar("Used", u.allowance.as_ref(), true)]
                            } else {
                                vec![
                                    detail_bar("5 h", u.five_hour.as_ref(), false),
                                    detail_bar("Week", u.week.as_ref(), false),
                                ]
                            })),
                    )
                    .child(
                        h("div")
                            .class("sdet-row")
                            .child(h("div").class("sdet-k").txt("Details"))
                            .child(
                                h("div")
                                    .class("udet")
                                    .kids(u.details.iter().map(|d| {
                                        h("div")
                                            .class(format!("urow {}", usage_level(d.percent)))
                                            .child(h("span").txt(d.label.clone()))
                                            .child(h("span").class("mono").txt(d.value.clone()))
                                            .child(
                                                h("span")
                                                    .class("faint")
                                                    .txt(exact_reset_text(d.resets_at, now())),
                                            )
                                    }))
                                    .child(when(!mistral && u.details.is_empty(), || {
                                        h("div")
                                            .class("faint")
                                            .txt("No further limits reported.")
                                            .into()
                                    }))
                                    .child(when(has_at, || {
                                        let a = u.at.unwrap_or(0.0);
                                        h("div")
                                            .class("faint uasof")
                                            .txt(format!("read at {}", local_hm(a)))
                                            .into()
                                    })),
                            ),
                    ),
            )
            .child(
                h("div").class("acts").child(
                    h("button")
                        .typ("button")
                        .class("btn")
                        .disabled(busy)
                        .click(|_| trigger_refresh())
                        .txt(if busy { "Refreshing…" } else { "Refresh" }),
                ),
            )
        },
    )
}

pub fn view(a: &mut App, s: &Snapshot) -> VNode {
    // Each completed reading is pushed on the state stream, including manual refreshes.
    let subs: Vec<&Subscription> = s
        .usage
        .iter()
        .flatten()
        .filter(|u| u.status != "none")
        .collect();
    if subs.is_empty() {
        return VNode::Empty;
    }
    let busy = a.overview.usage.busy;
    h("section")
        .class("usage")
        .child(
            h("div")
                .class("shrow ushead")
                .child(h("h3").class("sh").txt("Subscriptions"))
                .child(
                    h("button")
                        .typ("button")
                        .class(if busy { "iconbtn sm spinning" } else { "iconbtn sm" })
                        .disabled(busy)
                        .attr("aria-label", "Refresh")
                        .title(if busy { "Reading…" } else { "Refresh" })
                        .click(|_| trigger_refresh())
                        .child(icon("refresh", 14)),
                ),
        )
        .child(h("div").class("usubs").kids(subs.into_iter().map(sub)))
        .into()
}

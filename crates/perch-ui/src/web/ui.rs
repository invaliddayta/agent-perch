//! Small shared pieces (`ui.tsx`): icons, state dots and chips, the context meter, the Resume
//! button.

use super::app::{now, with};
use super::dom::{El, VNode, h, request_render, when};
use super::util::*;
use crate::fmt::{ago, ctx_level, k_tok};
use crate::logic::{Shown, color};
use crate::types::Status;
use wasm_bindgen_futures::spawn_local;

/// Lucide icon shapes (MIT): one `tag|attr=value|…` per element.
fn shapes(n: &str) -> &'static [&'static str] {
    match n {
        "chat" => &["path|d=M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"],
        "finger" => &[
            "path|d=M12 10a2 2 0 0 0-2 2c0 1.02-.1 2.51-.26 4",
            "path|d=M14 13.12c0 2.38 0 6.38-1 8.88",
            "path|d=M17.29 21.02c.12-.6.43-2.3.5-3.02",
            "path|d=M2 12a10 10 0 0 1 18-6",
            "path|d=M2 16h.01",
            "path|d=M21.8 16c.2-2 .131-5.354 0-6",
            "path|d=M5 19.5C5.5 18 6 15 6 12a6 6 0 0 1 .34-2",
            "path|d=M8.65 22c.21-.66.45-1.32.57-2",
            "path|d=M9 6.8a6 6 0 0 1 9 5.2v2",
        ],
        "grid" => &[
            "rect|x=3|y=3|width=7|height=9|rx=1.5",
            "rect|x=14|y=3|width=7|height=5|rx=1.5",
            "rect|x=14|y=12|width=7|height=9|rx=1.5",
            "rect|x=3|y=16|width=7|height=5|rx=1.5",
        ],
        "term" => &[
            "polyline|points=4 17 10 11 4 5",
            "line|x1=12|y1=19|x2=20|y2=19",
        ],
        "gear" => &[
            "circle|cx=12|cy=12|r=3",
            "path|d=M19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z",
        ],
        "send" => &["path|d=m22 2-7 20-4-9-9-4z", "path|d=M22 2 11 13"],
        "mic" => &[
            "rect|x=9|y=2|width=6|height=12|rx=3",
            "path|d=M19 10v1a7 7 0 0 1-14 0v-1",
            "line|x1=12|y1=18|x2=12|y2=22",
        ],
        "stop" => &["rect|x=6|y=6|width=12|height=12|rx=2"],
        "image" => &[
            "rect|x=3|y=3|width=18|height=18|rx=2",
            "circle|cx=9|cy=9|r=2",
            "path|d=m21 15-3.1-3.1a2 2 0 0 0-2.8 0L6 21",
        ],
        "server" => &[
            "rect|x=2|y=2|width=20|height=8|rx=2",
            "rect|x=2|y=14|width=20|height=8|rx=2",
            "path|d=M6 6h.01",
            "path|d=M6 18h.01",
        ],
        "laptop" => &[
            "path|d=M18 5a2 2 0 0 1 2 2v8.526a2 2 0 0 0 .212.897l1.068 2.127a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45l1.068-2.127A2 2 0 0 0 4 15.526V7a2 2 0 0 1 2-2z",
            "path|d=M20.054 15.987H3.946",
        ],
        "x" => &["path|d=M18 6 6 18", "path|d=m6 6 12 12"],
        "back" => &["path|d=m15 18-6-6 6-6"],
        "right" => &["path|d=m9 18 6-6-6-6"],
        "up" => &["path|d=m18 15-6-6-6 6"],
        "down" => &["path|d=m6 9 6 6 6-6"],
        "plus" => &["path|d=M5 12h14", "path|d=M12 5v14"],
        "minus" => &["path|d=M5 12h14"],
        "copy" => &[
            "rect|x=9|y=9|width=13|height=13|rx=2",
            "path|d=M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1",
        ],
        "enter" => &[
            "polyline|points=9 10 4 15 9 20",
            "path|d=M20 4v7a4 4 0 0 1-4 4H4",
        ],
        "keyboard" => &[
            "rect|x=2|y=6|width=20|height=12|rx=2",
            "path|d=M6 10h.01M10 10h.01M14 10h.01M18 10h.01M7 14h10",
        ],
        "history" => &[
            "path|d=M3 12a9 9 0 1 0 3-6.7L3 8",
            "path|d=M3 3v5h5",
            "path|d=M12 7v5l4 2",
        ],
        "fit" => &[
            "path|d=M15 3h6v6",
            "path|d=M9 21H3v-6",
            "path|d=M21 3l-7 7",
            "path|d=M3 21l7-7",
        ],
        "refresh" => &["path|d=M21 12a9 9 0 1 1-3-6.7L21 8", "path|d=M21 3v5h-5"],
        "external" => &[
            "path|d=M15 3h6v6",
            "path|d=M10 14 21 3",
            "path|d=M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6",
        ],
        "type" => &[
            "polyline|points=4 7 4 4 20 4 20 7",
            "line|x1=9|y1=20|x2=15|y2=20",
            "line|x1=12|y1=4|x2=12|y2=20",
        ],
        "paste" => &[
            "path|d=M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2",
            "rect|x=8|y=2|width=8|height=4|rx=1",
        ],
        "clip" => &[
            "path|d=m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l8.57-8.57A4 4 0 1 1 18 8.84l-8.59 8.57a2 2 0 0 1-2.83-2.83l8.49-8.48",
        ],
        "file" => &[
            "path|d=M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z",
            "path|d=M14 2v4a2 2 0 0 0 2 2h4",
        ],
        "sparkle" => &["path|d=M12 3l1.9 5.6L19.5 10l-5.6 1.9L12 17.5l-1.9-5.6L4.5 10l5.6-1.4z"],
        "clock" => &[
            "circle|cx=12|cy=12|r=10",
            "polyline|points=12 6 12 12 16 14",
        ],
        _ => &[],
    }
}

pub fn icon(n: &str, size: u32) -> VNode {
    let s = size.to_string();
    h("svg")
        .attr("width", s.clone())
        .attr("height", s)
        .attr("viewBox", "0 0 24 24")
        .attr("fill", "none")
        .attr("stroke", "currentColor")
        .attr("stroke-width", "2")
        .attr("stroke-linecap", "round")
        .attr("stroke-linejoin", "round")
        .attr("aria-hidden", "true")
        .kids(shapes(n).iter().map(|e| {
            let mut parts = e.split('|');
            let mut el = h(parts.next().unwrap_or_default());
            for kv in parts {
                let (k, v) = kv.split_once('=').expect("icon attribute");
                el = el.attr(k, v);
            }
            el
        }))
        .into()
}

/// The frame of every detail sheet: scrim, grab bar, and a header of `head` (icon or dot, the
/// `h2`, chips) with the close button. `body` adds the sheet's content to it.
pub fn sheet(class: &str, label: String, close: fn(), head: Vec<VNode>, body: impl FnOnce(El) -> El) -> VNode {
    let frame = h("div")
        .class(format!("sheet {class}"))
        .attr("role", "dialog")
        .attr("aria-label", label)
        .child(h("div").class("grab"))
        .child(
            h("header").kids(head).child(h("span").class("sp")).child(
                h("button")
                    .typ("button")
                    .class("iconbtn")
                    .click(move |_| close())
                    .attr("aria-label", "Close")
                    .child(icon("x", 18)),
            ),
        );
    h("div")
        .attr("style", "display: contents")
        .child(h("div").class("scrim").click(move |_| close()))
        .child(body(frame))
        .into()
}

/// A meter filled to `pct` percent.
pub fn meter(pct: f64) -> El {
    h("span")
        .class("meter")
        .child(h("i").style(format!("width: {}%", crate::fmt::num(pct.clamp(0.0, 100.0)))))
}

/// The quiet "›" at the end of a list row that opens a sheet.
pub fn chev() -> VNode {
    h("span")
        .class("chev")
        .attr("aria-hidden", "true")
        .child(icon("right", 14))
        .into()
}

pub fn dot(s: &str, pulse: bool) -> VNode {
    h("span")
        .class(format!("dot {}", if pulse { "pulse" } else { "" }))
        .style(format!("--c: {}", color(s)))
        .into()
}

/// A chip with its own text (background work: "waiting · 4 subagents").
pub fn chip_text(s: Shown, label: &str) -> VNode {
    h("span")
        .class(format!(
            "chip {}",
            if s == Shown::Needs { "pulse" } else { "" }
        ))
        .style(format!("--c: {}", color(s.key())))
        .txt(label)
        .into()
}

/// How full an agent's context is.
pub fn ctx_meter(w: &Status) -> VNode {
    if w.context.is_none() && w.compacted.unwrap_or(0.0) == 0.0 {
        return VNode::Empty;
    }
    let pct = w.context;
    let limit = w.ctx_limit.or(w.ctx_window);
    let toks = match (w.ctx_tokens, limit) {
        (Some(t), Some(l)) if l != 0.0 => format!("{}/{}", k_tok(t), k_tok(l)),
        _ => String::new(),
    };
    let compacted = w.compacted.filter(|c| *c != 0.0);
    let comp = match compacted {
        Some(c) => format!("compacted {} ago ({})", ago(c, now()), clock(c)),
        None => "never compacted".into(),
    };
    let mut title = vec![match pct {
        None => "context: not measured since the last compaction (next reply)".to_string(),
        Some(p) => format!(
            "context {toks} tokens, {}% of where pi compacts",
            crate::fmt::num(p)
        ),
    }];
    if let (Some(win), Some(l)) = (w.ctx_window.filter(|x| *x != 0.0), limit)
        && l != win
    {
        title.push(format!(
            "compacts at {} · model window {}",
            k_tok(l),
            k_tok(win)
        ));
    }
    title.push(comp);
    h("span")
        .class(format!("ctxm {}", ctx_level(pct)))
        .title(title.join("\n"))
        .child(
            h("span")
                .class("row mono")
                .child(h("span").class("pct").txt(match pct {
                    None => "ctx ?".to_string(),
                    Some(p) => format!("ctx {}%", crate::fmt::num(p)),
                }))
                .child(when(!toks.is_empty(), || {
                    h("span").class("tok").txt(toks.clone()).into()
                })),
        )
        .child(h("span").class("bar").child(h("i").style(format!(
            "width: {}%",
            crate::fmt::num(pct.unwrap_or(0.0).min(100.0))
        ))))
        .child(match compacted {
            Some(c) => h("span")
                .class("cmp")
                .txt(format!("compacted {} ago", ago(c, now())))
                .into(),
            None => VNode::Empty,
        })
        .into()
}

/// Start a dead agent again: runs its run.sh, which continues its conversation.
pub fn resume_button(busy: bool, name: &str) -> VNode {
    let name = name.to_string();
    h("button")
        .class("btn go")
        .disabled(busy)
        .click(move |e| {
            e.stop_propagation();
            let name = name.clone();
            with(|a| a.resume_busy.insert(name.clone()));
            spawn_local(async move {
                let r = api("/api/resume", Some(crate::json::json!({ "name": name }))).await;
                if let Some(err) = error_of(&r) {
                    alert(&err);
                    with(|a| a.resume_busy.remove(&name));
                    request_render();
                } else {
                    timeout(10_000, move || {
                        with(|a| a.resume_busy.remove(&name));
                        request_render();
                    });
                }
            });
        })
        .txt(if busy { "starting…" } else { "Resume" })
        .into()
}

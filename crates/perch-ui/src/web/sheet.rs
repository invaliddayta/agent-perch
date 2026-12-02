//! Worker detail (`sheet.tsx`): a bottom sheet on a phone, a dialog on a desktop.

use super::app::{App, go, now, with};
use super::attach::{self, Att, chips, picker};
use super::dom::{VNode, h, request_render, text, when};
use super::ui::{chip_text, dot, icon, resume_button, sheet};
use super::util::*;
use super::voice::{new_draft, voice_button, voice_status};
use crate::fmt::{ago, money, short_dir, short_model};
use crate::logic::{Shown, background_lines, encode_uri_component, shown, status_label, term_href};
use crate::md::md;
use crate::types::{Mail, Snapshot, Status};
use crate::voice_draft::VoiceDraft;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

pub struct Current {
    pub name: String,
    pub tap_ts: f64,
}

#[derive(Default)]
pub struct State {
    pub current: Option<Current>,
    brief: Option<String>,
    show_brief: bool,
    att: Option<Att>,
    /// The "Tell" composer, keyed by worker name.
    tell: Option<(String, VoiceDraft)>,
}

impl State {
    pub fn sweep(&mut self) {
        if self.current.is_none()
            && let Some((_, d)) = self.tell.take()
        {
            d.dispose();
        }
    }
}

/// explain: also ask the boss for a fresh summary. Off by default: opening a card only shows
/// it; the sheet's "Ask the boss how it is going" button asks on demand.
pub fn open_sheet(name: &str, explain: bool) {
    let name = name.to_string();
    let changed = with(|a| {
        let changed = a.sheet.current.as_ref().is_none_or(|c| c.name != name);
        a.sheet.current = Some(Current {
            name: name.clone(),
            tap_ts: if explain { date_now() + 1e12 } else { 0.0 },
        });
        changed
    });
    if changed {
        load_brief(&name);
    }
    request_render();
    if explain {
        spawn_local(request_explain(name));
    }
}

fn load_brief(name: &str) {
    with(|a| {
        a.sheet.brief = None;
        a.sheet.show_brief = false;
        // Reset before a newly opened form can pick or receive a file.
        if let Some(att) = &a.sheet.att {
            attach::clear(att);
            att.borrow_mut().err.clear();
        }
    });
    let name = name.to_string();
    spawn_local(async move {
        let r = api(
            &format!("/api/agent?name={}", encode_uri_component(&name)),
            None,
        )
        .await;
        let brief = r
            .get("brief")
            .and_then(|b| b.as_str())
            .unwrap_or_default()
            .to_string();
        with(|a| {
            if a.sheet.current.as_ref().is_some_and(|c| c.name == name) {
                a.sheet.brief = Some(brief);
            }
        });
        request_render();
    });
}

async fn request_explain(name: String) {
    let ok = with(|a| match a.sheet.current.as_mut() {
        Some(c) if c.name == name => {
            c.tap_ts = date_now() + 1e12; // waiting
            true
        }
        _ => false,
    });
    if !ok {
        return;
    }
    request_render();
    let r = api("/api/tap", Some(crate::json::json!({ "worker": name }))).await;
    let ts = r.get("ts").and_then(|t| t.as_f64()).filter(|t| *t != 0.0);
    with(|a| {
        if let Some(c) = a.sheet.current.as_mut().filter(|c| c.name == name) {
            c.tap_ts = ts.map(|t| t - 1500.0).unwrap_or(0.0);
        }
    });
    request_render();
}

pub fn close() {
    with(|a| a.sheet.current = None);
    request_render();
}

fn tell(name: &str, att: &Att, draft: &VoiceDraft) -> VNode {
    let state = draft.state();
    let ready = attach::ready(att, draft);
    let send = {
        let (att, draft, name) = (att.clone(), draft.clone(), name.to_string());
        move || {
            let (a2, n2) = (att.clone(), name.clone());
            attach::composer_send(&att, &draft, Some(name.clone()), move || {
                if with(|a| a.sheet.current.as_ref().map(|c| c.name.clone())) != Some(n2) {
                    return;
                }
                attach::clear(&a2);
                close();
                go("#/boss");
            });
        }
    };
    let err = att.borrow().err.clone();
    let [file_input, att_btn] = picker(att, draft, state.busy, false);
    let (a1, d1, d2) = (att.clone(), draft.clone(), draft.clone());
    h("form")
        .key(name.to_string())
        .class("tell")
        .on("submit", move |e| {
            e.prevent_default();
            send();
        })
        .on_quiet("dragover", |e| {
            if e.dyn_ref::<web_sys::DragEvent>()
                .and_then(|d| d.data_transfer())
                .is_some_and(|d| d.types().includes(&"Files".into(), 0))
            {
                e.prevent_default();
            }
        })
        .on("drop", move |e| {
            let files = attach::files_of_list(
                e.dyn_ref::<web_sys::DragEvent>()
                    .and_then(|d| d.data_transfer())
                    .and_then(|d| d.files()),
            );
            if files.is_empty() {
                return;
            }
            e.prevent_default();
            attach::composer_add(&a1, &d1, files);
        })
        .child(when(!err.is_empty(), || {
            h("div").class("err").txt(err.clone()).into()
        }))
        .child(voice_status(draft, &state, None))
        .child(chips(att, state.busy))
        .child(
            h("div")
                .class("row")
                .child(file_input)
                .child(att_btn)
                .child(
                    h("input")
                        .class("txt")
                        .value(state.text.clone())
                        .attr(
                            "placeholder",
                            format!("Tell the boss what {name} should do…"),
                        )
                        .attr("enterkeyhint", "send")
                        .readonly(state.busy)
                        .on("input", move |e| d2.edit(target_value(e)))
                        .on_quiet("paste", attach::paste_handler(att.clone(), draft.clone())),
                )
                .child(voice_button(draft, &state, state.busy))
                .child(
                    h("button")
                        .class("btn")
                        .disabled(!ready)
                        .child(if state.busy {
                            h("span").class("spin").into()
                        } else {
                            text("Send")
                        }),
                ),
        )
        .into()
}

/// Messages to the worker that have not landed yet: "✉ 2 waiting · 12m", amber after 10 minutes.
fn mail_row(w: &Status) -> VNode {
    let mail = w.mail.clone().unwrap_or_default();
    let Some(oldest) = mail.first() else {
        return VNode::Empty;
    };
    let late = now() - oldest.ts > 10.0 * 60_000.0;
    let where_ = |m: &Mail| -> String {
        match m.state.as_str() {
            "held" => "held for its next run".into(),
            "queued" => "in its inbox".into(),
            _ => match &w.tool {
                Some(t) => format!("waits for {} ({})", t.name, ago(t.since, now())),
                None => "in its queue".into(),
            },
        }
    };
    let why = match w.state.as_str() {
        "dead" | "stopped" => format!("{}: lands on resume", w.state),
        "offline" => format!(
            "{}: lands when it is back",
            w.offline.clone().unwrap_or_default()
        ),
        _ => where_(oldest),
    };
    let title: Vec<String> = mail
        .iter()
        .map(|m| {
            format!(
                "{} from {}, {} ago, {}: {}",
                if m.kind == "message" { "tell" } else { &m.kind },
                m.from,
                ago(m.ts, now()),
                where_(m),
                m.text
            )
        })
        .collect();
    h("div")
        .class(format!("mailrow mono{}", if late { " late" } else { "" }))
        .title(title.join("\n"))
        .txt(format!(
            "✉ {} waiting · {} · ",
            mail.len(),
            ago(oldest.ts, now())
        ))
        .child(h("span").class("why").txt(why))
        .into()
}

pub fn view(a: &mut App, s: &Snapshot) -> VNode {
    let Some((cur_name, tap)) = a.sheet.current.as_ref().map(|c| (c.name.clone(), c.tap_ts)) else {
        return VNode::Empty;
    };
    let Some(w) = s.workers.iter().find(|x| x.name == cur_name) else {
        return VNode::Empty;
    };
    let att = a.sheet.att.get_or_insert_with(attach::new_att).clone();
    if let Some(m) = s.upload_max {
        att.borrow_mut().max = m;
    }
    if a.sheet.tell.as_ref().is_none_or(|(n, _)| *n != w.name) {
        if let Some((_, d)) = a.sheet.tell.take() {
            d.dispose();
        }
        a.sheet.tell = Some((w.name.clone(), new_draft(String::new(), vec![])));
    }
    let draft = a
        .sheet
        .tell
        .as_ref()
        .map(|(_, d)| d.clone())
        .expect("tell draft");
    let st = shown(s, w);
    let n = w.milestones.len();
    let at = w.completed.min(n);
    let waiting = tap > date_now() + 1e11;
    let expl = if tap != 0.0 {
        s.chat.iter().rev().find(|l| {
            l.from == "boss" && l.worker.as_deref() == Some(w.name.as_str()) && l.ts >= tap
        })
    } else {
        None
    };
    let asked = tap > 0.0;
    let brief = a.sheet.brief.clone().unwrap_or_default();
    let show_brief = a.sheet.show_brief;
    let resume_busy = a.resume_busy.contains(&w.name);
    let worker_qs = super::overview::questions_for_worker(a, s, &w.name);
    let bg = background_lines(s, w).join(", ");
    let here = w
        .node
        .clone()
        .or_else(|| s.host.clone())
        .unwrap_or_else(|| "here".into());
    let wname = w.name.clone();
    sheet(
        "",
        w.name.clone(),
        close,
        vec![
            dot(st.key(), st == Shown::Needs),
            h("h2").txt(w.name.clone()).into(),
            chip_text(st, &status_label(s, w)),
        ],
        |el| {
            el.child(
                h("div")
                    .class("loc")
                    .title(format!(
                        "{here}{}",
                        w.where_dir
                            .as_ref()
                            .map(|d| format!(": {d}"))
                            .unwrap_or_default()
                    ))
                    .child(
                        h("span")
                            .class(format!(
                                "dev mono{}{}",
                                if w.node.is_some() { " node" } else { "" },
                                if w.state == "offline" { " off" } else { "" }
                            ))
                            .txt(here.clone()),
                    )
                    .child(match w.identity.as_deref().filter(|s| !s.is_empty()) {
                        Some(id) => h("span")
                            .class(format!("id mono id-{id}"))
                            .title(if id == "host" {
                                "identity: host (unsandboxed)"
                            } else {
                                "worker identity"
                            })
                            .txt(id)
                            .into(),
                        None => VNode::Empty,
                    })
                    .child(match &w.where_dir {
                        Some(d) => h("span").class("dir mono").txt(short_dir(d)).into(),
                        None => VNode::Empty,
                    }),
            )
            .child(
                h("div")
                    .class("facts mono")
                    .child(when(
                        w.model.as_deref().is_some_and(|m| !m.is_empty()),
                        || h("span").txt(short_model(w.model.as_deref())).into(),
                    ))
                    .child(when(
                        w.thinking.as_deref().is_some_and(|t| !t.is_empty()),
                        || h("span").txt(w.thinking.clone().unwrap_or_default()).into(),
                    ))
                    .child(h("span").txt(match w.subagent_cost.filter(|&s| s > 0.0) {
                        Some(s) => format!("{} (incl. {} subagents)", money(w.cost + s), money(s)),
                        None => money(w.cost),
                    }))
                    .child(match w.context {
                        Some(c) => h("span").txt(format!("ctx {}%", crate::fmt::num(c))).into(),
                        None => VNode::Empty,
                    })
                    .child(h("span").txt(format!("up {}", ago(w.started, now()))))
                    .child(h("span").txt(format!("updated {} ago", ago(w.updated, now()))))
                    .child(when(!bg.is_empty(), || {
                        h("span").txt(format!("background: {bg}")).into()
                    })),
            )
            .child(h("p").class("headline").txt(w.headline.clone()))
            .child(mail_row(w))
            .child(when(w.state == "offline", || {
                h("div")
                    .class("offline-line")
                    .txt(format!(
                        "{}: last report shown; messages wait",
                        w.offline.clone().unwrap_or_default()
                    ))
                    .into()
            }))
            .child(match &w.error {
                Some(e) if (st == Shown::Error || w.state == "dead") && !e.is_empty() => {
                    h("div").class("errline").txt(e.clone()).into()
                }
                _ => VNode::Empty,
            })
            .child(worker_qs)
            .child(
                h("div")
                    .class("bosssays")
                    .child(
                        h("div")
                            .class("lbl")
                            .child(icon("sparkle", 13))
                            .txt(" boss")
                            .txt(
                                expl.map(|e| format!(" · {}", clock(e.ts)))
                                    .unwrap_or_default(),
                            ),
                    )
                    .child::<VNode>(match expl {
                        Some(e) => h("div").class("md").html(md(&e.text)).into(),
                        None if asked || waiting => h("div")
                            .class("faint")
                            .child(
                                h("span")
                                    .class("dots")
                                    .child(h("i"))
                                    .child(h("i"))
                                    .child(h("i")),
                            )
                            .txt(format!(" looking at {}…", w.name))
                            .into(),
                        None => h("button")
                            .class("btn")
                            .click(move |_| spawn_local(request_explain(wname.clone())))
                            .txt("Ask the boss how it is going")
                            .into(),
                    }),
            )
            .child(when(n > 0, || {
                h("ol")
                    .class("mlist")
                    .kids(w.milestones.iter().enumerate().map(|(k, m)| {
                        h("li")
                            .class(if k < at {
                                "d"
                            } else if k == at {
                                "a"
                            } else {
                                ""
                            })
                            .child(h("span").class("mk").txt(if k < at {
                                "✓"
                            } else if k == at {
                                "▸"
                            } else {
                                ""
                            }))
                            .txt(m.clone())
                    }))
                    .into()
            }))
            .child(when(!brief.is_empty(), || {
                h("div")
                    .class("brief")
                    .child(
                        h("button")
                            .class("link")
                            .click(|_| with(|a| a.sheet.show_brief = !a.sheet.show_brief))
                            .txt(if show_brief {
                                "Hide brief"
                            } else {
                                "Show brief"
                            }),
                    )
                    .child(when(show_brief, || {
                        h("div").class("md").html(md(&brief)).into()
                    }))
                    .into()
            }))
            .child(tell(&w.name, &att, &draft))
            .child(
                h("div")
                    .class("acts")
                    .child(when(w.state == "dead" || w.state == "stopped", || {
                        resume_button(resume_busy, &w.name)
                    }))
                    .child(match &w.tmux {
                        Some(t) if w.state != "stopped" && w.state != "dead" => h("a")
                            .class("btn")
                            .href(term_href(t))
                            .click(|_| close())
                            .child(icon("term", 15))
                            .txt(" Open terminal")
                            .into(),
                        _ => VNode::Empty,
                    }),
            )
        },
    )
}

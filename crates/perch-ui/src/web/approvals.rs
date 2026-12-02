//! Approvals: end-to-end encrypted credential/action approval requests, approved on the phone
//! with a biometric prompt. The page lists them and, inside the Android app, asks the app to
//! approve or deny an id (`perchApp.approve/deny`); the app answers through
//! `window.perchApprovalResult(id, message)`. In a browser the buttons become "approve on the phone".

use super::app::{App, now, with};
use super::dom::{VNode, h, request_render, when};
use super::ui::{dot, icon};
use super::util::*;
use crate::fmt::{ago, left};
use crate::types::{Lease, PendingApproval, Snapshot};
use std::collections::{HashMap, HashSet};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[derive(Default)]
pub struct State {
    results: HashMap<String, String>,
    decided: HashSet<String>,
    lease_err: String,
    gone: Vec<String>,
}

pub fn install_bridge() {
    let f = Closure::<dyn FnMut(String, String)>::new(|id: String, msg: String| {
        with(|a| {
            // A request the app answered leaves the open list at once.
            if msg.starts_with("Released") || msg.starts_with("Denied") {
                a.approvals.decided.insert(id);
            } else {
                a.approvals.results.insert(id, msg);
            }
        });
        request_render();
    });
    let _ = js_sys::Reflect::set(&win(), &"perchApprovalResult".into(), &f.into_js_value());
}

pub fn can_approve() -> bool {
    app_has("approve")
}

/// The open requests, without the ones just answered here.
fn open<'a>(a: &App, s: &'a Snapshot) -> Vec<&'a PendingApproval> {
    s.approvals
        .iter()
        .flatten()
        .filter(|x| !a.approvals.decided.contains(&x.id))
        .collect()
}

pub fn open_count(a: &App, s: &Snapshot) -> usize {
    open(a, s).len()
}

fn who(worker: &str, host: &str) -> String {
    if !worker.is_empty() {
        worker.into()
    } else if !host.is_empty() {
        host.into()
    } else {
        "an agent".into()
    }
}

/// Shown when the phone holds no synced blob for the entry yet (perch-approvals `on_phone`):
/// typically a newly added entry not yet synced to the mobile device.
pub const LAPTOP_HINT: &str = "Not on the phone yet. Approve it on the trust-authority desktop to sync this entry to the phone. The request waits until then.";

/// Shown where the page cannot approve (a browser, not the phone app).
const PHONE_ONLY: &str = "Approving needs the perch app on the phone (fingerprint). Here you can see what is waiting.";

/// Only the laptop's dialog can answer it (no blob on the phone for its entry yet).
fn laptop_only(x: &PendingApproval) -> bool {
    x.laptop_only.unwrap_or(false)
}

fn card(a: &App, x: &PendingApproval, compact: bool) -> VNode {
    let res = a.approvals.results.get(&x.id).cloned();
    let app = can_approve();
    let laptop = laptop_only(x);
    let compact = compact || laptop;
    let unlock = x.kind.as_deref() == Some("desktop-unlock");
    let broker = x.kind.as_deref() == Some("broker");
    let (id1, id2) = (x.id.clone(), x.id.clone());
    h("div")
        .key(x.id.clone())
        .class(format!("acard {}{}", if compact { "compact" } else { "" }, if laptop { " laptop" } else { "" }))
        .child(
            h("div")
                .class("who")
                .child(dot("needs", true))
                .child(h("b").txt(who(&x.worker, &x.host)))
                .child(h("span").class("faint").txt(format!(
                    "{}{} ago",
                    if !x.worker.is_empty() && !x.host.is_empty() {
                        format!("{} · ", x.host)
                    } else {
                        String::new()
                    },
                    ago(x.created, now())
                )))
                .child(when(x.test.unwrap_or(false), || {
                    h("span").class("chip").txt("TEST").into()
                })),
        )
        .child(
            h("div")
                .class(format!("entry {}", if unlock || broker { "" } else { "mono" }))
                .txt(if unlock {
                    format!("Unlock laptop ({}: screen + keyring)", x.host)
                } else {
                    x.entry.clone()
                }),
        )
        .child(match &x.grants {
            Some(g) if !g.is_empty() && !unlock => h("div")
                .class("grants")
                .txt(format!("{} {g}", who(&x.worker, &x.host)))
                .into(),
            _ => VNode::Empty,
        })
        .child(when(!x.purpose.is_empty(), || {
            h("div")
                .class("why")
                .attr_if(broker, "style", "white-space:pre-wrap")
                .txt(x.purpose.clone())
                .into()
        }))
        .child::<VNode>(if laptop {
            let id = x.id.clone();
            h("div")
                .class("onlaptop")
                .child(h("span").class("faint").txt(LAPTOP_HINT))
                .child(when(app, move || {
                    h("button")
                        .class("btn sm")
                        .click(move |_| {
                            app_call("deny", &[JsValue::from_str(&id)]);
                        })
                        .txt("Deny")
                        .into()
                }))
                .into()
        } else if app {
            h("div")
                .class("opts")
                .child(
                    h("button")
                        .class("btn sm")
                        .click(move |_| {
                            app_call("deny", &[JsValue::from_str(&id1)]);
                        })
                        .txt("Deny"),
                )
                .child(
                    h("button")
                        .class("btn sm go")
                        .click(move |_| {
                            app_call("approve", &[JsValue::from_str(&id2)]);
                        })
                        .child(icon("finger", 16))
                        .txt(" Approve"),
                )
                .into()
        } else {
            h("div")
                .class("onphone faint")
                .child(icon("finger", 14))
                .txt(" Approve on phone (Perch app → Approvals)")
                .into()
        })
        .child(res.map(|r| VNode::from(h("div").class("res").txt(r))))
        .into()
}

/// Above the Boss chat: the requests the phone can answer as compact cards; the ones only the
/// laptop can answer as one line that leads to the Approvals tab, so they never cover the chat.
pub fn pinned(a: &App, s: &Snapshot) -> VNode {
    let (laptop, phone): (Vec<_>, Vec<_>) = open(a, s).into_iter().partition(|x| laptop_only(x));
    if laptop.is_empty() && phone.is_empty() {
        return VNode::Empty;
    }
    let n = laptop.len();
    h("div")
        .class("acards")
        .kids(phone.into_iter().map(|x| card(a, x, true)))
        .child(when(n > 0, || {
            h("a")
                .class("alaptop")
                .href("#/approvals")
                .child(icon("finger", 14))
                .child(h("span").txt(format!(
                    "{n} {} for the laptop: not on the phone yet",
                    if n == 1 { "request waits" } else { "requests wait" }
                )))
                .child(icon("right", 14))
                .into()
        }))
        .into()
}

/// The open requests, as cards (overview, Approvals tab).
pub fn cards(a: &App, s: &Snapshot, compact: bool) -> VNode {
    let list = open(a, s);
    if list.is_empty() {
        return VNode::Empty;
    }
    h("div")
        .class("acards")
        .kids(list.into_iter().map(|x| card(a, x, compact)))
        .into()
}

/// The active leases: worker, entry, time left, and Revoke (no fingerprint needed; it only
/// removes access). The daemon drops it within 15 s; until then it shows "revoking…".
fn leases(a: &App, list: &[Lease]) -> VNode {
    if list.is_empty() {
        return VNode::Empty;
    }
    let err = a.approvals.lease_err.clone();
    h("div")
        .class("leases")
        .child(h("h3").class("sh").txt("Active approvals"))
        .child(h("div").class("list").kids(list.iter().map(|l| {
            let id = l.id.clone();
            let on = l.on.clone().unwrap_or_default();
            h("div")
                .key(l.id.clone())
                .class("lease")
                .child(
                    h("div")
                        .class("lw")
                        .child(h("b").txt(if l.worker.is_empty() {
                            l.host.clone()
                        } else {
                            l.worker.clone()
                        }))
                        .child(h("span").class("mono").txt(
                            if l.only.as_deref() == Some("desktop-unlock") {
                                format!("Unlock laptop ({})", l.host)
                            } else {
                                l.entry.clone()
                            },
                        ))
                        .child(h("span").class("faint").txt(format!(
                            "{} left{}{}",
                            left(l.expires, date_now()),
                            if on.is_empty() {
                                String::new()
                            } else {
                                format!(" · unlocked {}", on.join(", "))
                            },
                            if l.stale.unwrap_or(false) {
                                format!(" · {} not responding", l.host)
                            } else {
                                String::new()
                            }
                        ))),
                )
                .child::<VNode>(
                    if l.revoking.unwrap_or(false) || a.approvals.gone.contains(&l.id) {
                        h("span").class("faint").txt("revoking…").into()
                    } else {
                        h("button")
                            .class("btn sm")
                            .click(move |_| {
                                let id = id.clone();
                                spawn_local(async move {
                                    let r = api(
                                        &format!("/api/leases/{id}/revoke"),
                                        Some(crate::json::json!({})),
                                    )
                                    .await;
                                    with(|a| match error_of(&r) {
                                        Some(e) => a.approvals.lease_err = e,
                                        None => a.approvals.gone.push(id),
                                    });
                                    request_render();
                                });
                            })
                            .txt("Revoke")
                            .into()
                    },
                )
        })))
        .child(when(!err.is_empty(), || {
            h("div").class("res").txt(err.clone()).into()
        }))
        .into()
}

/// The Approvals tab: open requests and active leases.
pub fn view(a: &mut App, s: &Snapshot) -> VNode {
    let list = open(a, s);
    h("div")
        .class("view approvals")
        .child(
            h("header")
                .class("vh")
                .child(h("h1").txt("Approvals"))
                .child(h("span").class("sub").txt(if list.is_empty() { String::new() } else { format!("{} open", list.len()) }))
                .child(h("span").class("sp"))
                .child(h("a").class("iconbtn").href("#/settings").attr("aria-label", "Settings").child(icon("gear", 18))),
        )
        .child(
            h("div")
                .class("pad")
                .child::<VNode>(if list.is_empty() {
                    h("div")
                        .class("empty")
                        .child(icon("finger", 34))
                        .child(h("h2").txt("No pending approvals"))
                        .child(h("p").txt("When an agent needs a password, it appears here. Approving with your fingerprint releases that single entry for this task until it finishes (at most 12 h)."))
                        .child(when(!can_approve(), || h("p").class("note").txt(PHONE_ONLY).into()))
                        .into()
                } else {
                    h("div")
                        .child(cards(a, s, false))
                        .child(when(!can_approve(), || h("p").class("hint").txt(PHONE_ONLY).into()))
                        .into()
                })
                .child(leases(a, s.leases.as_deref().unwrap_or(&[]))),
        )
        .into()
}

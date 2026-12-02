//! A tmux session in the browser (the view part of `terminal.tsx`). Phone first: a key bar for
//! the keys a soft keyboard lacks, a line composer that keeps the phone's autocorrect and
//! dictation, touch scrolling through tmux history, a copyable history view, and reconnects.
//!
//! The terminal engine itself (screen model, renderer, input, its WebSocket) is the separate
//! `perch-term` wasm, loaded on the first terminal open (`window.perchTerm()`, set by the boot
//! loader) and driven through its `TermHandle`.

use super::app::{App, with};
use super::devices::session_list;
use super::dom::{VNode, h, request_render, when};
use super::ui::{dot, icon};
use super::util::*;
use crate::logic::{encode_uri_component, session_state};
use crate::types::Snapshot;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[wasm_bindgen]
extern "C" {
    /// `perch-term`'s handle on one mounted terminal (crates/perch-term/src/web.rs).
    #[derive(Clone)]
    pub type TermHandle;
    #[wasm_bindgen(method)]
    fn dispose(this: &TermHandle);
    #[wasm_bindgen(method, js_name = setActive)]
    fn set_active(this: &TermHandle, active: bool);
    #[wasm_bindgen(method, js_name = setFit)]
    fn set_fit(this: &TermHandle, fit: bool);
    #[wasm_bindgen(method, js_name = setFont)]
    fn set_font(this: &TermHandle, n: f64);
    #[wasm_bindgen(method)]
    fn reconnect(this: &TermHandle);
    #[wasm_bindgen(method, js_name = toggleCtrl)]
    fn toggle_ctrl(this: &TermHandle);
    #[wasm_bindgen(method)]
    fn key(this: &TermHandle, d: &str, desk: bool);
    #[wasm_bindgen(method)]
    fn arrow(this: &TermHandle, c: &str, desk: bool);
    #[wasm_bindgen(method)]
    fn paste(this: &TermHandle, text: &str, enter: bool);
    #[wasm_bindgen(method)]
    fn flash(this: &TermHandle, text: &str);
    #[wasm_bindgen(method)]
    fn conn(this: &TermHandle) -> u8;
    #[wasm_bindgen(method)]
    fn ctrl(this: &TermHandle) -> bool;
    #[wasm_bindgen(method)]
    fn err(this: &TermHandle) -> String;
    #[wasm_bindgen(method)]
    fn toast(this: &TermHandle) -> String;
    #[wasm_bindgen(method)]
    fn grid(this: &TermHandle) -> Vec<u32>;
    #[wasm_bindgen(method, js_name = gridBy)]
    fn grid_by(this: &TermHandle) -> Option<String>;
}

type T = TermHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conn {
    Connecting,
    Live,
    Closed,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
struct Grid {
    cols: usize,
    rows: usize,
    shared: bool,
    by: Option<String>,
}

pub fn font_key(desk: bool) -> &'static str {
    if desk {
        "np-font-desk"
    } else {
        "np-font-phone"
    }
}

thread_local! {
    static ONCHANGE: JsValue = Closure::<dyn Fn()>::new(request_render).into_js_value();
}

/// The `perch-term` module, loaded on the first terminal open (`window.perchTerm`).
fn module() -> Option<Result<JsValue, ()>> {
    super::lazy::module("perchTerm")
}

fn mount(
    m: &JsValue,
    host: &web_sys::HtmlElement,
    name: &str,
    font: f64,
    active: bool,
) -> Option<T> {
    let opts = js_sys::Object::new();
    let set = |k: &str, v: &JsValue| js_sys::Reflect::set(&opts, &k.into(), v);
    set("font", &font.into()).ok()?;
    set("active", &active.into()).ok()?;
    ONCHANGE.with(|f| set("onchange", f)).ok()?;
    let t = super::lazy::call(m, "mount", &[host, &name.into(), &opts])?;
    Some(t.unchecked_into())
}

#[derive(Default)]
pub struct State {
    term: Option<(String, T)>,
    /// The terminal's host element while it is in the page (mounted, maybe still waiting for
    /// the module), with its session.
    host: Option<(String, web_sys::HtmlElement)>,
    name: String,
    font: f64,
    fit: bool,
    compose: bool,
    line: String,
    hist: Option<String>,
    pick: bool,
}

fn current() -> Option<T> {
    with(|a| a.term.term.as_ref().map(|(_, t)| t.clone()))
}

/// No terminal stays connected: close the one there is.
pub fn release(a: &mut App) {
    if let Some((_, t)) = a.term.term.take() {
        t.dispose();
    }
}

fn cap(t: &str) -> String {
    let mut c = t.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

fn change_font(d: f64, desk: bool) {
    let n = with(|a| {
        a.term.font = (a.term.font + d).clamp(7.0, 24.0);
        a.term.font
    });
    ls_set(font_key(desk), &crate::fmt::num(n));
    if let Some(t) = current() {
        t.set_font(n);
    }
}

fn toggle_fit() {
    let next = with(|a| {
        a.term.fit = !a.term.fit;
        a.term.fit
    });
    if let Some(t) = current() {
        t.set_fit(next);
    }
}

fn open_history(name: String) {
    with(|a| a.term.hist = Some(String::new()));
    spawn_local(async move {
        let r = api(
            &format!("/api/history?session={}", encode_uri_component(&name)),
            None,
        )
        .await;
        let text = match error_of(&r) {
            Some(e) => format!("({e})"),
            None => r
                .get("text")
                .and_then(|t| t.as_str())
                .filter(|t| !t.is_empty())
                .unwrap_or("(empty)")
                .to_string(),
        };
        with(|a| {
            if a.term.hist.is_some() {
                a.term.hist = Some(text);
            }
        });
        request_render();
    });
}

fn reconnect() {
    if let Some(t) = current() {
        t.reconnect();
    }
}

pub fn view(a: &mut App, s: &Snapshot, name: &str, active: bool, desk: bool) -> VNode {
    let st = &mut a.term;
    if st.name != name {
        st.name = name.to_string();
        st.font = ls_get(font_key(desk))
            .and_then(|f| crate::fmt::parse_num(&f))
            .filter(|f: &f64| *f > 0.0)
            .unwrap_or(if desk { 13.0 } else { 12.0 });
        st.fit = false;
        st.compose = !desk;
        st.line.clear();
        st.hist = None;
        st.pick = false;
    }
    // The host is in the page but the module wasn't in when it mounted: mount now.
    if st.term.is_none()
        && let Some((n, host)) = st.host.clone()
        && let Some(Ok(m)) = module()
    {
        st.term = mount(&m, &host, &n, st.font, active).map(|t| (n, t));
    }
    let (conn, grid, err, toast, ctrl) = match &st.term {
        Some((n, t)) if n == name => {
            t.set_active(active);
            let g = t.grid();
            (
                match t.conn() {
                    1 => Conn::Live,
                    2 => Conn::Closed,
                    3 => Conn::Error,
                    _ => Conn::Connecting,
                },
                (g.len() == 3).then(|| Grid {
                    cols: g[0] as usize,
                    rows: g[1] as usize,
                    shared: g[2] != 0,
                    by: t.grid_by(),
                }),
                t.err(),
                t.toast(),
                t.ctrl(),
            )
        }
        _ if matches!(module(), Some(Err(()))) => (
            Conn::Error,
            None,
            "Could not load the terminal.".to_string(),
            String::new(),
            false,
        ),
        _ => (Conn::Connecting, None, String::new(), String::new(), false),
    };
    let (font, fit, compose, line, hist, pick) = (
        st.font,
        st.fit,
        st.compose,
        st.line.clone(),
        st.hist.clone(),
        st.pick,
    );
    let state = session_state(s, name);
    let shared_note = grid.as_ref().is_some_and(|g| g.shared) && active && !fit;
    let (n1, n2, n3) = (name.to_string(), name.to_string(), name.to_string());
    let key = move |d: &'static str| {
        move |_: &web_sys::Event| {
            if let Some(t) = current() {
                t.key(d, desk);
            }
        }
    };
    h("div")
        .key(format!("term:{name}"))
        .class(format!(
            "view termview {}",
            if active { "" } else { "hidden" }
        ))
        .child(
            h("header")
                .class("vh term-h")
                .child(
                    h("button")
                        .class("tname")
                        .click(|_| with(|a| a.term.pick = !a.term.pick))
                        .attr("aria-expanded", pick.to_string())
                        .child(dot(&state, state == "needs"))
                        .child(h("b").txt(name))
                        .child(icon("down", 14)),
                )
                .child(
                    h("span")
                        .class(format!(
                            "conn {}",
                            match conn {
                                Conn::Live => "live",
                                Conn::Connecting => "connecting",
                                Conn::Closed => "closed",
                                Conn::Error => "error",
                            }
                        ))
                        .txt(match conn {
                            Conn::Live => grid
                                .as_ref()
                                .map(|g| format!("{}×{}", g.cols, g.rows))
                                .unwrap_or_else(|| "live".into()),
                            Conn::Connecting => "connecting…".into(),
                            Conn::Closed => "detached".into(),
                            Conn::Error => "reconnecting…".into(),
                        }),
                )
                .child(h("span").class("sp"))
                .child(
                    h("button")
                        .class("iconbtn")
                        .click(move |_| change_font(-1.0, desk))
                        .attr("aria-label", "Smaller text")
                        .title("Smaller text")
                        .child(icon("minus", 18)),
                )
                .child(h("span").class("mono fsz").txt(crate::fmt::num(font)))
                .child(
                    h("button")
                        .class("iconbtn")
                        .click(move |_| change_font(1.0, desk))
                        .attr("aria-label", "Larger text")
                        .title("Larger text")
                        .child(icon("plus", 18)),
                )
                .child(
                    h("button")
                        .class("iconbtn")
                        .click(move |_| open_history(n1.clone()))
                        .attr("aria-label", "History and copy")
                        .title("History and copy")
                        .child(icon("history", 18)),
                )
                .child(when(conn != Conn::Live, || {
                    h("button")
                        .class("iconbtn")
                        .click(|_| reconnect())
                        .attr("aria-label", "Reconnect")
                        .title("Reconnect")
                        .child(icon("refresh", 18))
                        .into()
                })),
        )
        .child(when(pick, || {
            h("div")
                .class("tpick")
                .click(|_| with(|a| a.term.pick = false))
                .child(session_list(s, Some(name), None))
                .into()
        }))
        .child(when(shared_note || fit, || {
            let g = grid.clone();
            h("div")
                .class("sharebar")
                .kids(if fit {
                    vec![
                        VNode::from(h("span").txt(format!(
                                "This screen sets the size{}.",
                                g.as_ref()
                                    .and_then(|g| g.by.clone())
                                    .map(|b| format!("; {b} sees it smaller"))
                                    .unwrap_or_default()
                            ))),
                        h("button")
                            .class("btn sm")
                            .click(|_| toggle_fit())
                            .txt("Give it back")
                            .into(),
                    ]
                } else {
                    vec![
                        VNode::from(h("span").txt(format!(
                                "{} is attached at {}×{}. Shown at its size so it isn't squeezed.",
                                cap(g
                                    .as_ref()
                                    .and_then(|g| g.by.as_deref())
                                    .unwrap_or("another client")),
                                g.as_ref().map(|g| g.cols).unwrap_or(0),
                                g.as_ref().map(|g| g.rows).unwrap_or(0)
                            ))),
                        h("button")
                            .class("btn sm")
                            .click(|_| toggle_fit())
                            .child(icon("fit", 14))
                            .txt(" Fit here")
                            .into(),
                    ]
                })
                .into()
        }))
        .child(
            h("div")
                .class("xwrap")
                .child(
                    h("div")
                        .class("xhost")
                        .keep()
                        .mounted(move |el| {
                            let host: web_sys::HtmlElement = el.clone().unchecked_into();
                            let (font, active) =
                                with(|a| (a.term.font, a.route.term_name() == Some(n2.as_str())));
                            // Without the module yet, `view` mounts once it is in.
                            let t = module()
                                .and_then(Result::ok)
                                .and_then(|m| mount(&m, &host, &n2, font, active));
                            let old = with(|a| {
                                a.term.host = Some((n2.clone(), host));
                                match t {
                                    Some(t) => a.term.term.replace((n2.clone(), t)),
                                    None => a.term.term.take(),
                                }
                            });
                            if let Some((_, o)) = old {
                                o.dispose();
                            }
                            request_render();
                        })
                        .unmounted(move || {
                            let gone = with(|a| {
                                if a.term.host.as_ref().is_some_and(|(n, _)| *n == n3) {
                                    a.term.host = None;
                                }
                                match &a.term.term {
                                    Some((n, _)) if *n == n3 => a.term.term.take(),
                                    _ => None,
                                }
                            });
                            if let Some((_, t)) = gone {
                                t.dispose();
                            }
                        }),
                )
                .child(when(!err.is_empty(), || {
                    h("div").class("xerr").txt(err.clone()).into()
                }))
                .child(when(conn == Conn::Closed, || {
                    h("div")
                        .class("xover")
                        .child(h("p").txt("The session ended or detached."))
                        .child(
                            h("button")
                                .class("btn")
                                .click(|_| reconnect())
                                .txt("Reconnect"),
                        )
                        .into()
                }))
                .child(when(!toast.is_empty(), || {
                    h("div").class("toast").txt(toast.clone()).into()
                })),
        )
        .child(
            h("div")
                .class("keybar")
                .on_quiet("pointerdown", |e| {
                    if e.target()
                        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                        .and_then(|t| t.closest("button").ok().flatten())
                        .is_some()
                    {
                        e.prevent_default();
                    }
                })
                .child(h("button").click(key("\x1b")).txt("Esc"))
                .child(h("button").click(key("\t")).txt("Tab"))
                .child(
                    h("button")
                        .class(if ctrl { "on" } else { "" })
                        .attr("aria-pressed", ctrl.to_string())
                        .click(|_| {
                            if let Some(t) = current() {
                                t.toggle_ctrl();
                            }
                        })
                        .txt("Ctrl"),
                )
                .child(h("button").click(key("\x03")).title("Ctrl+C").txt("^C"))
                .kids(
                    [
                        ("Left", "D", "back"),
                        ("Up", "A", "up"),
                        ("Down", "B", "down"),
                        ("Right", "C", "right"),
                    ]
                    .into_iter()
                    .map(|(label, c, ic)| {
                        h("button")
                            .attr("aria-label", label)
                            .click(move |_| {
                                if let Some(t) = current() {
                                    t.arrow(c, desk);
                                }
                            })
                            .child(icon(ic, 16))
                    }),
                )
                .child(
                    h("button")
                        .attr("aria-label", "Enter")
                        .click(key("\r"))
                        .child(icon("enter", 16)),
                )
                .child(
                    h("button")
                        .class(if compose { "on" } else { "" })
                        .attr("aria-label", "Type a line")
                        .title("Type a line (keeps autocorrect and dictation)")
                        .click(|_| with(|a| a.term.compose = !a.term.compose))
                        .child(icon("type", 16)),
                ),
        )
        .child(when(compose, || {
            let send_line = |enter: bool| {
                let line = with(|a| std::mem::take(&mut a.term.line));
                if let Some(t) = current() {
                    t.paste(&line, enter);
                }
            };
            h("form")
                .class("compose")
                .on("submit", move |e| {
                    e.prevent_default();
                    send_line(true);
                })
                .child(
                    h("input")
                        .class("txt")
                        .value(line.clone())
                        .attr("placeholder", format!("Type into {name}…"))
                        .attr("enterkeyhint", "send")
                        .attr("autocomplete", "off")
                        .on("input", |e| {
                            let v = target_value(e);
                            with(|a| a.term.line = v);
                        }),
                )
                .child(
                    h("button")
                        .typ("button")
                        .class("btn")
                        .disabled(line.is_empty())
                        .title("Insert without Enter")
                        .click(move |_| send_line(false))
                        .txt("Insert"),
                )
                .child(
                    h("button")
                        .class("btn go")
                        .attr("aria-label", "Send with Enter")
                        .child(icon("enter", 16)),
                )
                .into()
        }))
        .child(match hist {
            Some(text) => {
                let copy = text.clone();
                h("div")
                    .class("history")
                    .child(
                        h("header")
                            .class("vh")
                            .child(h("h1").txt(format!("History · {name}")))
                            .child(h("span").class("sp"))
                            .child(
                                h("button")
                                    .class("btn sm")
                                    .click(move |_| {
                                        let c = copy.clone();
                                        spawn_local(async move {
                                            let ok = copy_text(c).await;
                                            if let Some(t) = current() {
                                                t.flash(if ok {
                                                    "copied all"
                                                } else {
                                                    "select and copy by hand"
                                                });
                                            }
                                        });
                                    })
                                    .child(icon("copy", 14))
                                    .txt(" Copy all"),
                            )
                            .child(
                                h("button")
                                    .class("iconbtn")
                                    .click(|_| with(|a| a.term.hist = None))
                                    .attr("aria-label", "Close")
                                    .child(icon("x", 18)),
                            ),
                    )
                    .child(
                        h("pre")
                            .after(move |el| {
                                let el = el.clone();
                                timeout(0, move || el.set_scroll_top(el.scroll_height()));
                            })
                            .txt(if text.is_empty() {
                                "loading…".to_string()
                            } else {
                                text
                            }),
                    )
                    .into()
            }
            None => VNode::Empty,
        })
        .into()
}

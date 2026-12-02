//! The terminal engine (the xterm.js part of `terminal.tsx`): the `/api/term` WebSocket, the
//! [`Screen`] model, a Canvas2D renderer with the bundled `term-mono` font, and input through a
//! hidden textarea (keys, IME, phone keyboards, dictation, paste), mouse/wheel/touch scrolling,
//! selection with copy, sizing and the shared-size layout.
//!
//! The dashboard drives it through [`TermHandle`] (exported to JS); the view around it (header,
//! key bar, line composer, history) stays in `perch-ui`'s `termview`. Whenever what that view
//! shows changes (connection, grid, error, toast, sticky Ctrl), `opts.onchange` is called.

use crate::boxdraw;
use crate::keys::{self, Mods};
use crate::screen::{self, Color, Mouse, Pos, Screen};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{
    CanvasRenderingContext2d, Event, HtmlCanvasElement, HtmlElement, HtmlTextAreaElement,
    KeyboardEvent, MessageEvent, MouseEvent, TouchEvent, WebSocket, WheelEvent,
};

// ---------------------------------------------------------------- browser helpers

fn win() -> web_sys::Window {
    web_sys::window().expect("window")
}
fn doc() -> web_sys::Document {
    win().document().expect("document")
}
fn hidden() -> bool {
    doc().hidden()
}
fn timeout(ms: i32, f: impl FnOnce() + 'static) -> i32 {
    let c = Closure::once_into_js(f);
    win()
        .set_timeout_with_callback_and_timeout_and_arguments_0(c.unchecked_ref(), ms)
        .unwrap_or(0)
}
fn clear_timeout(id: i32) {
    win().clear_timeout_with_handle(id);
}
fn interval(ms: i32, f: impl Fn() + 'static) -> i32 {
    let c = Closure::<dyn FnMut()>::new(f);
    let id = win()
        .set_interval_with_callback_and_timeout_and_arguments_0(c.as_ref().unchecked_ref(), ms)
        .unwrap_or(0);
    c.forget();
    id
}

/// Clipboard copy that also works without HTTPS (hidden textarea + execCommand); as `perch-ui`.
async fn copy_text(text: String) -> bool {
    if win().is_secure_context() {
        let cb = win().navigator().clipboard();
        if wasm_bindgen_futures::JsFuture::from(cb.write_text(&text))
            .await
            .is_ok()
        {
            return true;
        }
    }
    let d = doc();
    let Ok(ta) = d.create_element("textarea") else {
        return false;
    };
    let ta: HtmlTextAreaElement = ta.unchecked_into();
    ta.set_value(&text);
    let _ = ta.set_attribute("readonly", "");
    let _ = ta.style().set_property("position", "fixed");
    let _ = ta.style().set_property("top", "0");
    let _ = ta.style().set_property("left", "0");
    let _ = ta.style().set_property("opacity", "0");
    if let Some(b) = d.body() {
        let _ = b.append_child(&ta);
    }
    ta.select();
    let _ = ta.set_selection_range(0, text.encode_utf16().count() as u32);
    let html: &web_sys::HtmlDocument = d.unchecked_ref();
    let ok = html.exec_command("copy").unwrap_or(false);
    ta.remove();
    ok
}

/// JS `String(n)`: integers without ".0"; other numbers formatted by JS (keeps Rust's float
/// formatter out of the wasm), as `perch-ui`'s `fmt::num`.
fn num(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        js_sys::Number::from(x)
            .to_string_with_radix(10)
            .map(String::from)
            .unwrap_or_default()
    }
}

fn px(x: f64) -> String {
    num(x) + "px"
}

/// A JSON string literal, escaped like `perch-ui`'s `json` writer (and serde_json).
fn json_str(s: &str) -> String {
    let mut o = String::from('"');
    let mut start = 0;
    for (i, b) in s.bytes().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..0x20 => "",
            _ => continue,
        };
        o.push_str(&s[start..i]);
        if esc.is_empty() {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            o.push_str("\\u00");
            o.push(HEX[(b >> 4) as usize] as char);
            o.push(HEX[(b & 15) as usize] as char);
        } else {
            o.push_str(esc);
        }
        start = i + 1;
    }
    o.push_str(&s[start..]);
    o.push('"');
    o
}

const FONT: &str = "\"Perch Mono\", \"DejaVu Sans Mono\", ui-monospace, Menlo, monospace";
const BG: &str = "#0a0c0f";
const FG: &str = "#dfe3e8";
const CURSOR: &str = "#f5c451";
const SELECTION: &str = "#3b4a63";
const ANSI: [&str; 16] = [
    "#1b1f24", "#ef8a80", "#9fd38a", "#e8c77d", "#86b0e0", "#c9a0dc", "#7fc4be", "#dfe3e8",
    "#6b7480", "#ffa198", "#b8e6a3", "#f5d996", "#a5c8f0", "#dcb8ec", "#9fdcd5", "#ffffff",
];
const LINE_HEIGHT: f64 = 1.1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conn {
    Connecting,
    Live,
    Closed,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    pub shared: bool,
    pub by: Option<String>,
}

/// What the view shows about the connection.
pub struct Ui {
    pub conn: Conn,
    pub grid: Option<Grid>,
    pub err: String,
    pub toast: String,
    pub ctrl: bool,
}

struct Touch {
    id: i32,
    y: f64,
    rest: f64,
    moved: bool,
}

pub struct Term {
    name: String,
    pub ui: Ui,
    screen: Screen,
    host: HtmlElement,
    root: HtmlElement,
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    ta: HtmlTextAreaElement,
    /// Font metrics per px of font size.
    w_per_px: f64,
    h_per_px: f64,
    base_per_px: f64,
    user_font: f64,
    font: f64,
    dpr: f64,
    ws: Option<WebSocket>,
    disposed: bool,
    retry: i32,
    backoff: i32,
    mode: &'static str,
    fit_mode: bool,
    active: bool,
    size_timer: i32,
    toast_timer: i32,
    ping: i32,
    focused: bool,
    composing: bool,
    anchor: Option<Pos>,
    mouse_down: Option<u8>,
    touch: Option<Touch>,
    raf: bool,
    full_redraw: bool,
    last_cursor: Option<(usize, usize)>,
    doc_listeners: Vec<(&'static str, js_sys::Function)>,
    ro: Option<web_sys::ResizeObserver>,
    keep: Vec<JsValue>,
    me: Weak<RefCell<Term>>,
    onchange: js_sys::Function,
}

pub type T = Rc<RefCell<Term>>;

fn el<E: JsCast>(tag: &str) -> E {
    doc().create_element(tag).expect("element").unchecked_into()
}

/// A JS callback that reaches the terminal (if it still exists).
fn cb<A: wasm_bindgen::convert::FromWasmAbi + 'static>(
    w: &Weak<RefCell<Term>>,
    f: impl Fn(&T, A) + 'static,
) -> JsValue {
    let w = w.clone();
    Closure::<dyn FnMut(A)>::new(move |a: A| {
        if let Some(t) = w.upgrade() {
            f(&t, a);
        }
    })
    .into_js_value()
}

fn listen(target: &web_sys::EventTarget, ev: &str, f: &JsValue, passive: bool, capture: bool) {
    let o = web_sys::AddEventListenerOptions::new();
    o.set_passive(passive);
    o.set_capture(capture);
    let _ = target.add_event_listener_with_callback_and_add_event_listener_options(
        ev,
        f.unchecked_ref(),
        &o,
    );
}

impl Term {
    /// Mount a terminal for tmux session `name` into `host` and connect.
    pub fn mount(
        host: HtmlElement,
        name: &str,
        font: f64,
        active: bool,
        onchange: js_sys::Function,
    ) -> T {
        let root: HtmlElement = el("div");
        root.set_class_name("xterm");
        let _ = root.set_attribute(
            "style",
            "position:relative;height:100%;overflow:hidden;touch-action:none",
        );
        let canvas: HtmlCanvasElement = el("canvas");
        let _ = canvas.set_attribute("style", "position:absolute;top:0;left:0");
        let ta: HtmlTextAreaElement = el("textarea");
        let _ = ta.set_attribute("style", "position:absolute;top:0;left:0;width:1px;height:1px;opacity:0;z-index:-5;padding:0;border:0;resize:none;overflow:hidden;font-size:16px;white-space:nowrap");
        let _ = ta.set_attribute("autocapitalize", "off");
        let _ = ta.set_attribute("autocorrect", "off");
        let _ = ta.set_attribute("autocomplete", "off");
        let _ = ta.set_attribute("spellcheck", "false");
        let _ = ta.set_attribute("aria-label", "Terminal input");
        let _ = ta.set_attribute("tabindex", "0");
        let _ = root.append_child(&canvas);
        let _ = root.append_child(&ta);
        host.set_inner_html("");
        let _ = host.append_child(&root);
        let ctx: CanvasRenderingContext2d = canvas
            .get_context("2d")
            .ok()
            .flatten()
            .expect("2d")
            .unchecked_into();
        let t = Rc::new(RefCell::new(Term {
            name: name.to_string(),
            ui: Ui {
                conn: Conn::Connecting,
                grid: None,
                err: String::new(),
                toast: String::new(),
                ctrl: false,
            },
            screen: Screen::new(80, 24),
            host: host.clone(),
            root: root.clone(),
            canvas,
            ctx,
            ta: ta.clone(),
            w_per_px: 0.6,
            h_per_px: 1.17,
            base_per_px: 0.93,
            user_font: font,
            font,
            dpr: 1.0,
            ws: None,
            disposed: false,
            retry: 0,
            backoff: 500,
            mode: if hidden() || !active {
                "passive"
            } else {
                "auto"
            },
            fit_mode: false,
            active,
            size_timer: 0,
            toast_timer: 0,
            ping: 0,
            focused: false,
            composing: false,
            anchor: None,
            mouse_down: None,
            touch: None,
            raf: false,
            full_redraw: true,
            last_cursor: None,
            doc_listeners: vec![],
            ro: None,
            keep: vec![],
            me: Weak::new(),
            onchange,
        }));
        t.borrow_mut().me = Rc::downgrade(&t);
        t.borrow_mut().screen.max_scrollback = 2000;
        t.borrow_mut().measure();
        let w = Rc::downgrade(&t);
        Self::wire(&t, &w);
        Self::connect(&t);
        t
    }

    fn wire(t: &T, w: &Weak<RefCell<Term>>) {
        let (root, ta, host) = {
            let b = t.borrow();
            (b.root.clone(), b.ta.clone(), b.host.clone())
        };
        let mut keep = vec![];
        // keyboard
        let f = cb(w, |t, e: KeyboardEvent| Term::on_key(t, &e));
        listen(&ta, "keydown", &f, false, false);
        keep.push(f);
        let f = cb(w, |t, e: web_sys::InputEvent| Term::on_input(t, &e));
        listen(&ta, "input", &f, false, false);
        keep.push(f);
        let f = cb(w, |t, _: Event| t.borrow_mut().composing = true);
        listen(&ta, "compositionstart", &f, true, false);
        keep.push(f);
        let f = cb(w, |t, e: web_sys::CompositionEvent| {
            t.borrow_mut().composing = false;
            let d = e.data().unwrap_or_default();
            let ta = t.borrow().ta.clone();
            ta.set_value("");
            if !d.is_empty() {
                Term::data(t, &d);
            }
        });
        listen(&ta, "compositionend", &f, true, false);
        keep.push(f);
        let f = cb(w, |t, e: web_sys::ClipboardEvent| {
            let text = e
                .clipboard_data()
                .and_then(|d| d.get_data("text/plain").ok())
                .unwrap_or_default();
            e.prevent_default();
            if !text.is_empty() {
                let b = t.borrow().screen.bracketed_paste;
                Term::send_input(t, &keys::paste(&text, b));
            }
        });
        listen(&ta, "paste", &f, false, false);
        keep.push(f);
        let f = cb(w, |t, _: Event| Term::set_focus(t, true));
        listen(&ta, "focus", &f, true, false);
        keep.push(f);
        let f = cb(w, |t, _: Event| Term::set_focus(t, false));
        listen(&ta, "blur", &f, true, false);
        keep.push(f);
        // mouse
        let f = cb(w, |t, e: MouseEvent| Term::on_mouse(t, &e, "down"));
        listen(&root, "mousedown", &f, false, false);
        keep.push(f);
        let f = cb(w, |t, e: MouseEvent| Term::on_mouse(t, &e, "move"));
        listen(&root, "mousemove", &f, true, false);
        keep.push(f);
        let f = cb(w, |t, e: MouseEvent| Term::on_mouse(t, &e, "up"));
        listen(&root, "mouseup", &f, true, false);
        keep.push(f);
        let f = cb(w, |t, e: WheelEvent| Term::on_wheel(t, &e));
        listen(&root, "wheel", &f, false, false);
        keep.push(f);
        let f = cb(w, |_, e: MouseEvent| e.prevent_default());
        listen(&root, "contextmenu", &f, false, false);
        keep.push(f);
        // touch: one finger scrolls tmux history; a tap focuses (opens the keyboard).
        let f = cb(w, |t, e: TouchEvent| Term::on_touch(t, &e, "start"));
        listen(&root, "touchstart", &f, true, true);
        keep.push(f);
        let f = cb(w, |t, e: TouchEvent| Term::on_touch(t, &e, "move"));
        listen(&root, "touchmove", &f, false, true);
        keep.push(f);
        let f = cb(w, |t, e: TouchEvent| Term::on_touch(t, &e, "end"));
        listen(&root, "touchend", &f, false, true);
        listen(&root, "touchcancel", &f, false, true);
        keep.push(f);
        // size
        let f = cb(w, |t, _: JsValue| {
            let (cw, ch) = {
                let b = t.borrow();
                (b.host.client_width(), b.host.client_height())
            };
            if cw == 0 || ch == 0 {
                return; // hidden
            }
            if t.borrow().ui.grid.as_ref().is_some_and(|g| g.shared) {
                t.borrow_mut().layout();
            }
            Term::report_size(t);
        });
        if let Ok(ro) = web_sys::ResizeObserver::new(f.unchecked_ref()) {
            ro.observe(&host);
            t.borrow_mut().ro = Some(ro);
        }
        keep.push(f);
        // a hidden tab or view never decides the window size
        let f = cb(w, |t, _: Event| Term::visibility(t));
        let _ = doc().add_event_listener_with_callback("visibilitychange", f.unchecked_ref());
        t.borrow_mut()
            .doc_listeners
            .push(("visibilitychange", f.clone().unchecked_into()));
        keep.push(f);
        // mouse up outside the terminal ends a drag
        let f = cb(w, |t, e: MouseEvent| {
            if t.borrow().anchor.is_some() || t.borrow().mouse_down.is_some() {
                Term::on_mouse(t, &e, "up");
            }
        });
        let _ = doc().add_event_listener_with_callback("mouseup", f.unchecked_ref());
        t.borrow_mut()
            .doc_listeners
            .push(("mouseup", f.clone().unchecked_into()));
        keep.push(f);
        // re-measure once the font is in
        if let Ok(fonts) = js_sys::Reflect::get(&doc(), &"fonts".into())
            && let Ok(ready) = js_sys::Reflect::get(&fonts, &"ready".into())
            && let Ok(p) = ready.dyn_into::<js_sys::Promise>()
        {
            let w = w.clone();
            let f = Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
                if let Some(t) = w.upgrade() {
                    t.borrow_mut().measure();
                    t.borrow_mut().layout();
                    Term::report_size(&t);
                }
            });
            let _ = p.then(&f);
            f.forget();
        }
        let w2 = w.clone();
        let ping = interval(25_000, move || {
            if let Some(t) = w2.upgrade() {
                t.borrow().send_ctl(r#"{"t":"ping"}"#);
            }
        });
        let mut b = t.borrow_mut();
        b.ping = ping;
        b.keep = keep;
    }

    // ------------------------------------------------------------ metrics & layout

    fn measure(&mut self) {
        self.ctx.set_font(&format!("100px {FONT}"));
        if let Ok(m) = self.ctx.measure_text("W") {
            let w = m.width();
            if w > 0.0 {
                self.w_per_px = w / 100.0;
            }
            let (a, d) = (m.font_bounding_box_ascent(), m.font_bounding_box_descent());
            if a > 0.0 {
                self.h_per_px = (a + d) / 100.0;
                self.base_per_px = a / 100.0;
            }
        }
        self.full_redraw = true;
    }

    fn cell(&self, size: f64) -> (f64, f64) {
        (
            (self.w_per_px * size * 100.0).round() / 100.0,
            (self.h_per_px * size * LINE_HEIGHT).ceil(),
        )
    }

    /// Columns/rows that fit the box at the user's font size.
    fn fit_size(&self) -> Option<(usize, usize)> {
        let (w, h) = (
            self.host.client_width() as f64,
            self.host.client_height() as f64,
        );
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let (cw, ch) = self.cell(self.user_font);
        Some((
            ((w / cw).floor() as usize).max(20),
            ((h / ch).floor() as usize).max(5),
        ))
    }

    /// Shared view: shrink the font until the other client's grid fits (never below 5 px).
    fn layout(&mut self) {
        let Some(g) = self.ui.grid.clone() else {
            return;
        };
        if self.screen.cols != g.cols || self.screen.rows != g.rows {
            self.screen.resize(g.cols, g.rows);
        }
        let mut size = self.user_font;
        if g.shared {
            let (w, h) = (
                self.host.client_width() as f64,
                self.host.client_height() as f64,
            );
            for _ in 0..40 {
                let (cw, ch) = self.cell(size);
                if size <= 5.0 || (cw * g.cols as f64 <= w && ch * g.rows as f64 <= h) {
                    break;
                }
                size = (size - 0.5).max(5.0);
            }
        }
        self.font = size;
        self.full_redraw = true;
        self.schedule_draw();
    }

    fn report_size(t: &T) {
        let w = Rc::downgrade(t);
        let mut b = t.borrow_mut();
        clear_timeout(b.size_timer);
        b.size_timer = timeout(80, move || {
            let Some(t) = w.upgrade() else { return };
            let mut b = t.borrow_mut();
            let Some((c, r)) = b.fit_size() else { return };
            if !b.ui.grid.as_ref().is_some_and(|g| g.shared)
                && (b.screen.cols != c || b.screen.rows != r)
            {
                b.screen.resize(c, r);
                b.full_redraw = true;
                b.schedule_draw();
            }
            b.send_ctl(&format!(r#"{{"cols":{c},"rows":{r},"t":"size"}}"#));
        });
    }

    // ------------------------------------------------------------ connection

    /// A control message, as compact JSON with sorted keys (what `perch-ui` sent before).
    fn send_ctl(&self, m: &str) {
        if let Some(ws) = &self.ws
            && ws.ready_state() == WebSocket::OPEN
        {
            let _ = ws.send_with_str(m);
        }
    }

    pub fn send(&self, d: &str) {
        self.send_ctl(&format!(r#"{{"d":{},"t":"in"}}"#, json_str(d)));
    }

    /// Tell the dashboard to re-render (its render request only schedules one).
    fn changed(&self) {
        let _ = self.onchange.call0(&JsValue::NULL);
    }

    fn set_conn(&mut self, c: Conn) {
        if self.ui.conn != c {
            self.ui.conn = c;
            self.changed();
        }
    }

    fn connect(t: &T) {
        let w = Rc::downgrade(t);
        let mut b = t.borrow_mut();
        if b.disposed {
            return;
        }
        b.set_conn(Conn::Connecting);
        b.font = b.user_font;
        let (c, r) = b.fit_size().unwrap_or((80, 24));
        let loc = win().location();
        let proto = if loc.protocol().unwrap_or_default() == "https:" {
            "wss"
        } else {
            "ws"
        };
        let url = format!(
            "{proto}://{}/api/term?session={}&cols={c}&rows={r}&mode={}",
            loc.host().unwrap_or_default(),
            String::from(js_sys::encode_uri_component(&b.name)),
            b.mode
        );
        let Ok(sock) = WebSocket::new(&url) else {
            b.set_conn(Conn::Error);
            return;
        };
        sock.set_binary_type(web_sys::BinaryType::Arraybuffer);
        let s2 = sock.clone();
        let is_cur =
            move |t: &T| t.borrow().ws.as_ref().is_some_and(|w| w == &s2) && !t.borrow().disposed;
        let ic = is_cur.clone();
        let onopen = cb(&w, move |t, _: JsValue| {
            if !ic(t) {
                return;
            }
            let mut b = t.borrow_mut();
            b.backoff = 500;
            if !b.ui.err.is_empty() {
                b.ui.err.clear();
            }
            b.set_conn(Conn::Live);
            b.screen.reset();
            b.full_redraw = true;
            b.schedule_draw();
        });
        sock.set_onopen(Some(onopen.unchecked_ref()));
        let ic = is_cur.clone();
        let onmsg = cb(&w, move |t, e: MessageEvent| {
            if !ic(t) {
                return;
            }
            let data = e.data();
            if let Some(buf) = data.dyn_ref::<js_sys::ArrayBuffer>() {
                let bytes = js_sys::Uint8Array::new(buf).to_vec();
                let mut b = t.borrow_mut();
                b.screen.write(&bytes);
                let replies = std::mem::take(&mut b.screen.responses);
                if !replies.is_empty() {
                    b.send(&replies);
                }
                b.schedule_draw();
                return;
            }
            let Some(s) = data.as_string() else { return };
            let Ok(m) = js_sys::JSON::parse(&s) else {
                return;
            };
            let get = |k: &str| js_sys::Reflect::get(&m, &JsValue::from_str(k)).unwrap_or_default();
            let mut b = t.borrow_mut();
            match get("t").as_string().as_deref() {
                Some("grid") => {
                    // a non-negative integer, else 0 (as `as_u64` did)
                    let n = |k: &str| {
                        get(k)
                            .as_f64()
                            .filter(|x| *x >= 0.0 && x.fract() == 0.0)
                            .map_or(0, |x| x as usize)
                    };
                    b.ui.grid = Some(Grid {
                        cols: n("cols").max(1),
                        rows: n("rows").max(1),
                        shared: get("shared").as_bool().unwrap_or(false),
                        by: get("by").as_string(),
                    });
                    b.layout();
                    b.changed();
                }
                Some("error") => {
                    b.ui.err = get("message").as_string().unwrap_or_default();
                    b.changed();
                }
                _ => {}
            }
        });
        sock.set_onmessage(Some(onmsg.unchecked_ref()));
        let ic = is_cur;
        let onclose = cb(&w, move |t, e: web_sys::CloseEvent| {
            if !ic(t) {
                return;
            }
            let normal = e.code() == 1000;
            let mut b = t.borrow_mut();
            b.set_conn(if normal { Conn::Closed } else { Conn::Error });
            if !normal {
                let w = Rc::downgrade(t);
                let delay = b.backoff;
                b.retry = timeout(delay, move || {
                    if let Some(t) = w.upgrade() {
                        Term::connect(&t);
                    }
                });
                b.backoff = (b.backoff * 2).min(8000);
            }
        });
        sock.set_onclose(Some(onclose.unchecked_ref()));
        b.keep.extend([onopen, onmsg, onclose]);
        b.keep.truncate(64); // the oldest sockets' callbacks are gone with them
        b.ws = Some(sock);
    }

    pub fn reconnect(t: &T) {
        {
            let mut b = t.borrow_mut();
            clear_timeout(b.retry);
            if let Some(ws) = b.ws.take() {
                let _ = ws.close_with_code(1000);
            }
        }
        Term::connect(t);
    }

    /// Going to another view or tab makes this terminal passive; coming back makes it size again.
    pub fn visibility(t: &T) {
        let reconnect = {
            let mut b = t.borrow_mut();
            let want = if hidden() || !b.active {
                "passive"
            } else if b.fit_mode {
                "fit"
            } else {
                "auto"
            };
            if want != b.mode {
                b.mode = want;
                b.send_ctl(&format!(r#"{{"mode":"{want}","t":"mode"}}"#));
            }
            !hidden()
                && b.ws
                    .as_ref()
                    .is_none_or(|w| w.ready_state() == WebSocket::CLOSED)
        };
        if reconnect {
            clear_timeout(t.borrow().retry);
            Term::connect(t);
        }
    }

    pub fn set_active(t: &T, active: bool) {
        if t.borrow().active != active {
            t.borrow_mut().active = active;
            Term::visibility(t);
            if active {
                t.borrow_mut().full_redraw = true;
                t.borrow_mut().schedule_draw();
                Term::report_size(t);
            }
        }
    }

    pub fn set_fit(t: &T, fit: bool) {
        t.borrow_mut().fit_mode = fit;
        Term::visibility(t);
        let b = t.borrow();
        b.send_ctl(&format!(r#"{{"mode":"{}","t":"mode"}}"#, b.mode));
    }

    pub fn set_font(t: &T, n: f64) {
        {
            let mut b = t.borrow_mut();
            b.user_font = n;
            b.font = n;
            b.layout();
            b.full_redraw = true;
            b.schedule_draw();
        }
        Term::report_size(t);
    }

    pub fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        clear_timeout(self.retry);
        clear_timeout(self.size_timer);
        clear_timeout(self.toast_timer);
        win().clear_interval_with_handle(self.ping);
        if let Some(ro) = self.ro.take() {
            ro.disconnect();
        }
        for (ev, f) in self.doc_listeners.drain(..) {
            let _ = doc().remove_event_listener_with_callback(ev, &f);
        }
        if let Some(ws) = self.ws.take() {
            let _ = ws.close_with_code(1000);
        }
        self.root.remove();
    }

    // ------------------------------------------------------------ input

    pub fn flash(t: &T, text: &str) {
        let w = Rc::downgrade(t);
        let mut b = t.borrow_mut();
        b.ui.toast = text.to_string();
        clear_timeout(b.toast_timer);
        b.toast_timer = timeout(1400, move || {
            if let Some(t) = w.upgrade() {
                t.borrow_mut().ui.toast.clear();
                t.borrow().changed();
            }
        });
        b.changed();
    }

    /// Typed data (the onData of xterm): the keybar's sticky Ctrl applies to one character.
    fn data(t: &T, d: &str) {
        let mut d = d.to_string();
        if t.borrow().ui.ctrl && d.chars().count() == 1 {
            d = keys::apply_sticky_ctrl(&d);
            t.borrow_mut().ui.ctrl = false;
            t.borrow().changed();
        }
        Term::send_input(t, &d);
    }

    fn send_input(t: &T, d: &str) {
        let mut b = t.borrow_mut();
        b.screen.scroll_to_bottom();
        b.screen.clear_selection();
        b.send(d);
        b.schedule_draw();
    }

    pub fn toggle_ctrl(t: &T) {
        let mut b = t.borrow_mut();
        b.ui.ctrl = !b.ui.ctrl;
    }

    pub fn key(t: &T, d: &str, desk: bool) {
        Term::send_input(t, d);
        if desk {
            Term::focus(t);
        }
    }

    /// Full-screen apps switch to application cursor keys (ESC O x instead of ESC [ x).
    pub fn arrow(t: &T, c: char, desk: bool) {
        let d = if t.borrow().screen.app_cursor {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[{c}")
        };
        Term::key(t, &d, desk);
    }

    /// Bracketed paste when the app asked for it, so a multi-line message stays one message.
    pub fn paste(t: &T, text: &str, enter: bool) {
        if !text.is_empty() {
            let b = t.borrow().screen.bracketed_paste;
            let d = if b {
                format!("\x1b[200~{text}\x1b[201~")
            } else {
                text.to_string()
            };
            Term::send_input(t, &d);
        }
        if enter {
            let w = Rc::downgrade(t);
            timeout(if text.is_empty() { 0 } else { 60 }, move || {
                if let Some(t) = w.upgrade() {
                    Term::send_input(&t, "\r");
                }
            });
        }
    }

    pub fn focus(t: &T) {
        let ta = t.borrow().ta.clone();
        let _ = ta.focus();
    }

    fn set_focus(t: &T, on: bool) {
        let mut b = t.borrow_mut();
        b.focused = on;
        if b.screen.focus_events {
            b.send(if on { "\x1b[I" } else { "\x1b[O" });
        }
        let (x, y) = b.screen.cursor();
        b.last_cursor = Some((x, y));
        b.full_redraw = true;
        b.schedule_draw();
    }

    fn copy_selection(t: &T, label: &'static str, fail: Option<&'static str>) {
        let text = t.borrow().screen.selection_text();
        if text.is_empty() {
            return;
        }
        let w = Rc::downgrade(t);
        wasm_bindgen_futures::spawn_local(async move {
            let ok = copy_text(text).await;
            if let Some(t) = w.upgrade() {
                match (ok, fail) {
                    (true, _) => Term::flash(&t, label),
                    (false, Some(f)) => Term::flash(&t, f),
                    _ => {}
                }
            }
        });
    }

    fn on_key(t: &T, e: &KeyboardEvent) {
        if t.borrow().composing || e.is_composing() || e.key_code() == 229 {
            return;
        }
        // Ctrl+Shift+C copies the selection; Ctrl/Cmd+V is left to the browser (a paste event).
        if e.ctrl_key() && e.shift_key() && e.code() == "KeyC" {
            e.prevent_default();
            Term::copy_selection(t, "copied", Some("copy failed"));
            return;
        }
        if e.meta_key()
            && !e.ctrl_key()
            && e.key().eq_ignore_ascii_case("c")
            && !t.borrow().screen.selection_text().is_empty()
        {
            e.prevent_default();
            Term::copy_selection(t, "copied", Some("copy failed"));
            return;
        }
        if (e.ctrl_key() || e.meta_key()) && !e.alt_key() && e.code() == "KeyV" {
            return;
        }
        let m = Mods {
            shift: e.shift_key(),
            alt: e.alt_key(),
            ctrl: e.ctrl_key(),
            meta: e.meta_key(),
        };
        let app = t.borrow().screen.app_cursor;
        // Shift+PageUp/Down scroll the local history.
        if e.shift_key() && (e.key() == "PageUp" || e.key() == "PageDown") {
            e.prevent_default();
            let mut b = t.borrow_mut();
            let n = b.screen.rows as isize - 1;
            b.screen
                .scroll_lines(if e.key() == "PageUp" { -n } else { n });
            b.schedule_draw();
            return;
        }
        if let Some(d) = keys::encode(&e.key(), &e.code(), m, app) {
            e.prevent_default();
            Term::data(t, &d);
        }
    }

    fn on_input(t: &T, e: &web_sys::InputEvent) {
        if t.borrow().composing || e.is_composing() {
            return;
        }
        let ta = t.borrow().ta.clone();
        let typ = e.input_type();
        let v = ta.value();
        ta.set_value("");
        match typ.as_str() {
            "deleteContentBackward" => Term::data(t, "\x7f"),
            "insertLineBreak" | "insertParagraph" => Term::data(t, "\r"),
            _ => {
                let d = if v.is_empty() {
                    e.data().unwrap_or_default()
                } else {
                    v
                };
                if !d.is_empty() {
                    Term::data(t, &d);
                }
            }
        }
    }

    /// Cell under a point (viewport row, column) and its absolute line.
    fn cell_at(&self, x: f64, y: f64) -> (usize, usize, usize) {
        let r = self.canvas.get_bounding_client_rect();
        let (cw, ch) = self.cell(self.font);
        let col = (((x - r.left()) / cw).floor().max(0.0) as usize)
            .min(self.screen.cols.saturating_sub(1));
        let row = (((y - r.top()) / ch).floor().max(0.0) as usize)
            .min(self.screen.rows.saturating_sub(1));
        (row, col, self.screen.view_top() + row)
    }

    fn mouse_mods(e: &MouseEvent) -> u8 {
        (e.shift_key() as u8) * 4 + (e.alt_key() as u8) * 8 + (e.ctrl_key() as u8) * 16
    }

    fn on_mouse(t: &T, e: &MouseEvent, kind: &str) {
        let mut b = t.borrow_mut();
        let (row, col, abs) = b.cell_at(e.client_x() as f64, e.client_y() as f64);
        let tracking = b.screen.mouse != Mouse::Off && !e.shift_key();
        match kind {
            "down" => {
                e.prevent_default();
                let ta = b.ta.clone();
                drop(b);
                let _ = ta.focus();
                let mut b = t.borrow_mut();
                if tracking {
                    let btn = e.button().clamp(0, 2) as u8;
                    b.mouse_down = Some(btn);
                    let r = screen::mouse_report(
                        b.screen.sgr_mouse,
                        btn,
                        col,
                        row,
                        false,
                        false,
                        Self::mouse_mods(e),
                    );
                    b.send(&r);
                } else if e.button() == 0 {
                    b.anchor = Some((abs, col));
                    b.screen.clear_selection();
                    b.schedule_draw();
                }
            }
            "move" => {
                if let Some(btn) = b.mouse_down {
                    if matches!(b.screen.mouse, Mouse::Button | Mouse::Any) {
                        let r = screen::mouse_report(
                            b.screen.sgr_mouse,
                            btn,
                            col,
                            row,
                            false,
                            true,
                            Self::mouse_mods(e),
                        );
                        b.send(&r);
                    }
                } else if let Some(a) = b.anchor {
                    let head = if (abs, col) >= a {
                        (abs, col + 1)
                    } else {
                        (abs, col)
                    };
                    b.screen.select(a, head);
                    b.schedule_draw();
                } else if b.screen.mouse == Mouse::Any && tracking {
                    let r = screen::mouse_report(
                        b.screen.sgr_mouse,
                        3,
                        col,
                        row,
                        false,
                        true,
                        Self::mouse_mods(e),
                    );
                    b.send(&r);
                }
            }
            _ => {
                if let Some(btn) = b.mouse_down.take() {
                    if b.screen.mouse != Mouse::X10 {
                        let r = screen::mouse_report(
                            b.screen.sgr_mouse,
                            btn,
                            col,
                            row,
                            true,
                            false,
                            Self::mouse_mods(e),
                        );
                        b.send(&r);
                    }
                } else if b.anchor.take().is_some() {
                    let len = b.screen.selection_text().chars().count();
                    drop(b);
                    if len > 1 {
                        Term::copy_selection(t, "copied selection", None);
                    }
                }
            }
        }
    }

    /// Wheel lines: to the app as wheel reports when it tracks the mouse, as arrow keys on the
    /// alternate screen, else through the local scrollback.
    fn scroll(t: &T, lines: isize, col: usize, row: usize) {
        if lines == 0 {
            return;
        }
        let mut b = t.borrow_mut();
        if b.screen.mouse != Mouse::Off {
            for _ in 0..lines.unsigned_abs().min(10) {
                let r = screen::mouse_report(
                    b.screen.sgr_mouse,
                    if lines < 0 { 64 } else { 65 },
                    col,
                    row,
                    false,
                    false,
                    0,
                );
                b.send(&r);
            }
        } else if b.screen.alt_screen() {
            let c = if lines < 0 { 'A' } else { 'B' };
            let k = if b.screen.app_cursor {
                format!("\x1bO{c}")
            } else {
                format!("\x1b[{c}")
            };
            for _ in 0..lines.unsigned_abs().min(10) {
                b.send(&k);
            }
        } else {
            b.screen.scroll_lines(lines);
            b.schedule_draw();
        }
    }

    fn on_wheel(t: &T, e: &WheelEvent) {
        e.prevent_default();
        let (row, col, _) = t.borrow().cell_at(e.client_x() as f64, e.client_y() as f64);
        let (_, ch) = {
            let b = t.borrow();
            b.cell(b.font)
        };
        let dy = e.delta_y();
        let lines = match e.delta_mode() {
            WheelEvent::DOM_DELTA_LINE => dy,
            WheelEvent::DOM_DELTA_PAGE => dy * t.borrow().screen.rows as f64,
            _ => dy / ch.max(1.0),
        };
        let n = if lines.abs() < 1.0 {
            lines.signum() as isize
        } else {
            lines.round() as isize
        };
        Term::scroll(t, n, col, row);
    }

    fn on_touch(t: &T, e: &TouchEvent, kind: &str) {
        let touches = e.touches();
        match kind {
            "start" => {
                let mut b = t.borrow_mut();
                b.touch = None;
                if touches.length() != 1 {
                    return;
                }
                let p = touches.get(0).expect("touch");
                b.touch = Some(Touch {
                    id: p.identifier(),
                    y: p.client_y() as f64,
                    rest: 0.0,
                    moved: false,
                });
                e.stop_propagation();
            }
            "move" => {
                let (lines, x, y) = {
                    let mut b = t.borrow_mut();
                    let Some(tc) = b.touch.as_mut() else { return };
                    let Some(p) = touches.get(0) else { return };
                    if touches.length() != 1 || p.identifier() != tc.id {
                        b.touch = None;
                        return;
                    }
                    tc.rest += tc.y - p.client_y() as f64;
                    tc.y = p.client_y() as f64;
                    e.stop_propagation();
                    if tc.rest.abs() < 8.0 && !tc.moved {
                        return;
                    }
                    tc.moved = true;
                    e.prevent_default();
                    let mouse = b.screen.mouse != Mouse::Off;
                    let (_, ch) = b.cell(b.font);
                    let step = ch.max(if mouse { 20.0 } else { 10.0 });
                    let tc = b.touch.as_mut().expect("touch");
                    let lines = (tc.rest / step).trunc();
                    tc.rest -= lines * step;
                    (lines as isize, p.client_x() as f64, p.client_y() as f64)
                };
                if lines != 0 {
                    let (row, col, _) = t.borrow().cell_at(x, y);
                    Term::scroll(t, lines, col, row);
                }
            }
            _ => {
                let tc = t.borrow_mut().touch.take();
                let Some(tc) = tc else { return };
                e.stop_propagation();
                if tc.moved {
                    e.prevent_default();
                } else {
                    Term::focus(t);
                }
            }
        }
    }

    // ------------------------------------------------------------ drawing

    fn schedule_draw(&mut self) {
        if self.raf || self.disposed {
            return;
        }
        self.raf = true;
        let w = self.me.clone();
        let f = Closure::once_into_js(move || {
            if let Some(t) = w.upgrade() {
                let mut b = t.borrow_mut();
                b.raf = false;
                b.draw();
            }
        });
        let _ = win().request_animation_frame(f.unchecked_ref());
    }

    fn color(c: Color, bold: bool, fg: bool) -> String {
        match c {
            Color::Default => (if fg { FG } else { BG }).to_string(),
            Color::Idx(i) if i < 16 => {
                let i = if fg && bold && i < 8 { i + 8 } else { i };
                ANSI[i as usize].to_string()
            }
            Color::Idx(i) => {
                let (r, g, b) = screen::palette_256(i);
                format!("rgb({r},{g},{b})")
            }
            Color::Rgb(r, g, b) => format!("rgb({r},{g},{b})"),
        }
    }

    fn draw(&mut self) {
        if self.disposed {
            return;
        }
        let dpr = win().device_pixel_ratio().max(1.0);
        let (cw, ch) = self.cell(self.font);
        let (cols, rows) = (self.screen.cols, self.screen.rows);
        let (w, h) = (cw * cols as f64, ch * rows as f64);
        let (pw, ph) = ((w * dpr).ceil() as u32, (h * dpr).ceil() as u32);
        if self.canvas.width() != pw || self.canvas.height() != ph || self.dpr != dpr {
            self.canvas.set_width(pw);
            self.canvas.set_height(ph);
            let st = self.canvas.style();
            let _ = st.set_property("width", &px(w));
            let _ = st.set_property("height", &px(h));
            self.dpr = dpr;
            self.full_redraw = true;
        }
        let ctx = &self.ctx;
        let _ = ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0);
        let mut dirty = self.screen.take_dirty();
        if std::mem::take(&mut self.full_redraw) {
            dirty.iter_mut().for_each(|d| *d = true);
        }
        let cursor = self.screen.cursor();
        if let Some((_, y)) = self.last_cursor
            && y < rows
        {
            dirty[y] = true;
        }
        if cursor.1 < rows {
            dirty[cursor.1] = true;
        }
        self.last_cursor = Some(cursor);
        let show_cursor = self.screen.cursor_visible && self.screen.view_offset == 0;
        let top = self.screen.view_top();
        let base = (self.base_per_px * self.font + (ch - self.h_per_px * self.font) / 2.0).round();
        ctx.set_text_baseline("alphabetic");
        for (y, d) in dirty.iter().enumerate() {
            if !*d || y >= rows {
                continue;
            }
            let row = self.screen.view_row(y).clone();
            let py = y as f64 * ch;
            ctx.set_fill_style_str(BG);
            ctx.fill_rect(0.0, py, w, ch);
            // backgrounds
            let mut x = 0;
            while x < cols {
                let c = row.cells.get(x).copied().unwrap_or_default();
                let inv = c.style.flags & screen::INVERSE != 0;
                let sel = self.screen.is_selected(top + y, x);
                let bg = if sel {
                    Some(SELECTION.to_string())
                } else if inv {
                    Some(Self::color(
                        c.style.fg,
                        c.style.flags & screen::BOLD != 0,
                        true,
                    ))
                } else if c.style.bg != Color::Default {
                    Some(Self::color(c.style.bg, false, false))
                } else {
                    None
                };
                if let Some(bg) = bg {
                    ctx.set_fill_style_str(&bg);
                    ctx.fill_rect(
                        x as f64 * cw,
                        py,
                        cw * if c.width == 2 { 2.0 } else { 1.0 } + 0.5,
                        ch,
                    );
                }
                x += 1;
            }
            // text, in runs of one style
            let mut x = 0;
            while x < cols {
                let c = row.cells.get(x).copied().unwrap_or_default();
                if c.width == 0 || c.ch == ' ' || c.style.flags & screen::HIDDEN != 0 {
                    x += 1;
                    continue;
                }
                let st = c.style;
                let mut run = String::new();
                run.push(c.ch);
                let ascii = c.ch.is_ascii() && c.width == 1;
                let mut end = x + c.width.max(1) as usize;
                if ascii {
                    while end < cols {
                        let n = row.cells.get(end).copied().unwrap_or_default();
                        if n.style != st
                            || n.width != 1
                            || !n.ch.is_ascii()
                            || self.screen.is_selected(top + y, end)
                                != self.screen.is_selected(top + y, x)
                        {
                            break;
                        }
                        run.push(n.ch);
                        end += 1;
                    }
                }
                let bold = st.flags & screen::BOLD != 0;
                let fg = if st.flags & screen::INVERSE != 0 {
                    if st.bg == Color::Default {
                        BG.to_string()
                    } else {
                        Self::color(st.bg, false, false)
                    }
                } else {
                    Self::color(st.fg, bold, true)
                };
                ctx.set_global_alpha(if st.flags & screen::DIM != 0 {
                    0.5
                } else {
                    1.0
                });
                ctx.set_fill_style_str(&fg);
                let px = x as f64 * cw;
                if draw_glyph(ctx, c.ch, px, py, cw, ch, self.font) {
                    ctx.set_global_alpha(1.0);
                    x = end;
                    continue;
                }
                ctx.set_font(&format!(
                    "{}{}{}px {FONT}",
                    if st.flags & screen::ITALIC != 0 {
                        "italic "
                    } else {
                        ""
                    },
                    if bold { "bold " } else { "" },
                    num(self.font)
                ));
                let _ = ctx.fill_text(run.trim_end(), px, py + base);
                let width = (end - x) as f64 * cw;
                if st.flags & screen::UNDERLINE != 0 {
                    ctx.fill_rect(px, py + base + 1.0, width, 1.0);
                }
                if st.flags & screen::STRIKE != 0 {
                    ctx.fill_rect(px, py + (ch / 2.0).round(), width, 1.0);
                }
                ctx.set_global_alpha(1.0);
                x = end;
            }
            // cursor
            if show_cursor && cursor.1 == y {
                let cx = cursor.0 as f64 * cw;
                let cell = row.cells.get(cursor.0).copied().unwrap_or_default();
                let cwid = cw * if cell.width == 2 { 2.0 } else { 1.0 };
                if self.focused {
                    ctx.set_fill_style_str(CURSOR);
                    match self.screen.cursor_shape {
                        3 | 4 => ctx.fill_rect(cx, py + ch - 2.0, cwid, 2.0),
                        5 | 6 => ctx.fill_rect(cx, py, 2.0, ch),
                        _ => {
                            ctx.fill_rect(cx, py, cwid, ch);
                            if cell.ch != ' ' && cell.width != 0 {
                                ctx.set_font(&format!("{}px {FONT}", num(self.font)));
                                ctx.set_fill_style_str(BG);
                                let _ = ctx.fill_text(&cell.ch.to_string(), cx, py + base);
                            }
                        }
                    }
                } else {
                    ctx.set_stroke_style_str(CURSOR);
                    ctx.set_line_width(1.0);
                    ctx.stroke_rect(cx + 0.5, py + 0.5, cwid - 1.0, ch - 1.0);
                }
            }
        }
        // Keep the IME / keyboard anchor near the cursor.
        let st = self.ta.style();
        let _ = st.set_property("left", &px((cursor.0 as f64 * cw).min(w - 1.0).max(0.0)));
        let _ = st.set_property("top", &px((cursor.1 as f64 * ch).min(h - 1.0).max(0.0)));
    }
}

/// Box-drawing and block characters as shapes that fill the cell (see `term::boxdraw`); false
/// when the font should draw `c`. Uses the current fill style and alpha.
fn draw_glyph(
    ctx: &CanvasRenderingContext2d,
    c: char,
    x: f64,
    y: f64,
    cw: f64,
    ch: f64,
    font: f64,
) -> bool {
    if let Some((bx, by, bw, bh, alpha)) = boxdraw::block(c) {
        let a = ctx.global_alpha();
        ctx.set_global_alpha(a * alpha);
        let (ex, ey) = (cw / 8.0, ch / 8.0);
        ctx.fill_rect(
            x + bx as f64 * ex,
            y + by as f64 * ey,
            bw as f64 * ex,
            bh as f64 * ey,
        );
        ctx.set_global_alpha(a);
        return true;
    }
    let Some([l, u, r, d]) = boxdraw::lines(c) else {
        return false;
    };
    let t1 = (font / 13.0).round().max(1.0);
    let thick = |w: u8| if w == 2 { t1 * 2.0 } else { t1 };
    let (cx, cy) = (
        (x + cw / 2.0 - t1 / 2.0).round(),
        (y + ch / 2.0 - t1 / 2.0).round(),
    );
    // a segment from the cell edge to just past the centre, so perpendicular lines meet
    let seg = |w: u8, horiz: bool, toward_start: bool| {
        if w == 0 {
            return;
        }
        let t = thick(w);
        let offs: &[f64] = if w == 3 { &[-t1, t1] } else { &[0.0] };
        for o in offs {
            if horiz {
                let yy = cy + o - (t - t1) / 2.0;
                let (x0, x1) = if toward_start {
                    (x, cx + t1 + if w == 3 { t1 } else { 0.0 })
                } else {
                    (cx - if w == 3 { t1 } else { 0.0 }, x + cw)
                };
                ctx.fill_rect(x0, yy, x1 - x0, t);
            } else {
                let xx = cx + o - (t - t1) / 2.0;
                let (y0, y1) = if toward_start {
                    (y, cy + t1 + if w == 3 { t1 } else { 0.0 })
                } else {
                    (cy - if w == 3 { t1 } else { 0.0 }, y + ch)
                };
                ctx.fill_rect(xx, y0, t, y1 - y0);
            }
        }
    };
    seg(l, true, true);
    seg(r, true, false);
    seg(u, false, true);
    seg(d, false, false);
    true
}

// ---------------------------------------------------------------- JS interface

/// The dashboard's handle on one mounted terminal.
#[wasm_bindgen]
pub struct TermHandle(T);

/// Mount a terminal for tmux session `session` into `host` and connect.
/// `opts`: `{font: number, active: boolean, onchange: () => void}`.
#[wasm_bindgen]
pub fn mount(host: HtmlElement, session: &str, opts: &JsValue) -> TermHandle {
    let get = |k: &str| js_sys::Reflect::get(opts, &JsValue::from_str(k)).unwrap_or_default();
    let onchange = get("onchange")
        .dyn_into::<js_sys::Function>()
        .unwrap_or_else(|_| js_sys::Function::new_no_args(""));
    let t = Term::mount(
        host,
        session,
        get("font").as_f64().unwrap_or(13.0),
        get("active").as_bool().unwrap_or(true),
        onchange,
    );
    t.borrow_mut().schedule_draw();
    TermHandle(t)
}

#[wasm_bindgen]
impl TermHandle {
    pub fn dispose(&self) {
        self.0.borrow_mut().dispose();
    }
    pub fn focus(&self) {
        Term::focus(&self.0);
    }
    /// Re-fit after the host box changed size (the ResizeObserver does this on its own).
    pub fn resize(&self) {
        self.0.borrow_mut().layout();
        Term::report_size(&self.0);
    }
    #[wasm_bindgen(js_name = setActive)]
    pub fn set_active(&self, active: bool) {
        Term::set_active(&self.0, active);
    }
    #[wasm_bindgen(js_name = setFit)]
    pub fn set_fit(&self, fit: bool) {
        Term::set_fit(&self.0, fit);
    }
    #[wasm_bindgen(js_name = setFont)]
    pub fn set_font(&self, n: f64) {
        Term::set_font(&self.0, n);
    }
    pub fn reconnect(&self) {
        Term::reconnect(&self.0);
    }
    #[wasm_bindgen(js_name = toggleCtrl)]
    pub fn toggle_ctrl(&self) {
        Term::toggle_ctrl(&self.0);
    }
    pub fn key(&self, d: &str, desk: bool) {
        Term::key(&self.0, d, desk);
    }
    /// `c`: the final byte of the cursor key (`A`..`D`).
    pub fn arrow(&self, c: &str, desk: bool) {
        if let Some(c) = c.chars().next() {
            Term::arrow(&self.0, c, desk);
        }
    }
    pub fn paste(&self, text: &str, enter: bool) {
        Term::paste(&self.0, text, enter);
    }
    pub fn flash(&self, text: &str) {
        Term::flash(&self.0, text);
    }
    /// 0 connecting, 1 live, 2 closed (detached), 3 error (reconnecting).
    pub fn conn(&self) -> u8 {
        match self.0.borrow().ui.conn {
            Conn::Connecting => 0,
            Conn::Live => 1,
            Conn::Closed => 2,
            Conn::Error => 3,
        }
    }
    pub fn ctrl(&self) -> bool {
        self.0.borrow().ui.ctrl
    }
    pub fn err(&self) -> String {
        self.0.borrow().ui.err.clone()
    }
    pub fn toast(&self) -> String {
        self.0.borrow().ui.toast.clone()
    }
    /// The tmux grid as `[cols, rows, shared (0/1)]`, empty before the server sent one.
    pub fn grid(&self) -> Vec<u32> {
        self.0.borrow().ui.grid.as_ref().map_or(vec![], |g| {
            vec![g.cols as u32, g.rows as u32, g.shared as u32]
        })
    }
    /// Who else is attached (with `grid`), if the server said.
    #[wasm_bindgen(js_name = gridBy)]
    pub fn grid_by(&self) -> Option<String> {
        self.0.borrow().ui.grid.as_ref().and_then(|g| g.by.clone())
    }
}

//! App shell (port of `main.tsx` + the live part of `store.ts`): global state, the SSE stream,
//! routing, layout (desk/phone/wide), the Android insets bridge and the render loop.

use super::dom::{Root, VNode, h, request_render, set_render_fn, when};
use super::ui::icon;
use super::util::*;
use super::{
    approvals, chat, devices, media_viewer, overview, reload, reviews, scheduled, settings, sheet,
    termview, usage,
};
use crate::logic::{Route, Unread, parse_route, term_exists, term_href};
use crate::types::Snapshot;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{EventSource, MessageEvent};

/// Shared, mutable state of one component instance.
pub type S<T> = Rc<RefCell<T>>;

pub fn s<T>(v: T) -> S<T> {
    Rc::new(RefCell::new(v))
}

/// Component instances that live while they are rendered (like Preact components keyed by
/// identity). `get` marks an instance as rendered; `sweep` drops the ones that were not.
pub struct Instances<T> {
    map: HashMap<String, S<T>>,
    seen: HashSet<String>,
}

impl<T> Default for Instances<T> {
    fn default() -> Self {
        Instances {
            map: HashMap::new(),
            seen: HashSet::new(),
        }
    }
}

impl<T> Instances<T> {
    pub fn get(&mut self, key: &str, init: impl FnOnce() -> T) -> S<T> {
        self.seen.insert(key.to_string());
        self.map
            .entry(key.to_string())
            .or_insert_with(|| s(init()))
            .clone()
    }
    pub fn sweep(&mut self, mut dispose: impl FnMut(&S<T>)) {
        let seen = std::mem::take(&mut self.seen);
        self.map.retain(|k, v| {
            let keep = seen.contains(k);
            if !keep {
                dispose(v);
            }
            keep
        });
    }
}

pub struct App {
    pub snap: Option<Rc<Snapshot>>,
    /// The live snapshot's JSON as the stream left it (patches apply to it); the lazily loaded
    /// views get it as text.
    pub snap_val: Option<crate::json::Value>,
    pub online: bool,
    pub loaded_version: Option<String>,
    pub stale: bool,
    pub reload_notice: String,
    pub route: Route,
    pub desk: bool,
    pub wide: bool,
    pub last_term: Option<String>,
    pub unread: Unread,
    pub lightbox: Option<media_viewer::MediaViewer>,
    pub resume_busy: HashSet<String>,
    pub overview: overview::State,
    pub chat: chat::State,
    pub sheet: sheet::State,
    pub approvals: approvals::State,
    pub reviews: reviews::State,
    pub scheduled: scheduled::State,
    pub term: termview::State,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static ROOT: RefCell<Option<Root>> = const { RefCell::new(None) };
    static SKEW: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// Run `f` with the app state. Never call it again from inside `f`.
pub fn with<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(a.borrow_mut().as_mut().expect("app started")))
}

/// The server's clock (snapshot `now` corrected for skew).
pub fn now() -> f64 {
    date_now() + SKEW.with(|s| s.get())
}

pub fn go(to: &str) {
    if let Ok(h) = win().location().hash()
        && h != to
    {
        let _ = win().location().set_hash(to);
    }
}

pub fn snapshot() -> Option<Rc<Snapshot>> {
    with(|a| a.snap.clone())
}

fn current_route() -> Route {
    let hash = win().location().hash().unwrap_or_default();
    parse_route(&hash, ls_get("np-home").as_deref())
}

pub fn start() {
    let route = current_route();
    let app = App {
        snap: None,
        snap_val: None,
        online: false,
        loaded_version: None,
        stale: false,
        reload_notice: String::new(),
        route: route.clone(),
        desk: media("(min-width: 900px)"),
        wide: media("(min-width: 1200px)"),
        last_term: ls_get("np-term").filter(|s| !s.is_empty()),
        unread: Unread {
            seen: ls_get("np-seen")
                .and_then(|s| crate::fmt::parse_num(&s))
                .unwrap_or(0.0),
            ..Default::default()
        },
        lightbox: None,
        resume_busy: HashSet::new(),
        overview: Default::default(),
        chat: chat::State::new(),
        sheet: Default::default(),
        approvals: Default::default(),
        reviews: Default::default(),
        scheduled: scheduled::State::init(),
        term: Default::default(),
    };
    APP.with(|a| *a.borrow_mut() = Some(app));
    let Some(container) = by_id("app") else {
        return;
    };
    ROOT.with(|r| *r.borrow_mut() = Some(Root::new(container)));
    set_render_fn(render);

    track_viewport();
    approvals::install_bridge();
    super::share::install_bridge();
    route_changed();
    listen_hash();
    listen_media();
    listen_global_keys();
    media_viewer::install_global_listeners();
    connect_events();
    {
        // Pages in the background (the phone app, other tabs) don't stream: the snapshot moved
        // gigabytes a day. Visible again: a new connection sends the whole state first.
        let f = Closure::<dyn FnMut()>::new(|| if hidden() { close_events() } else { connect_events() });
        let _ = doc().add_event_listener_with_callback("visibilitychange", f.as_ref().unchecked_ref());
        let _ = win().add_event_listener_with_callback("pageshow", f.as_ref().unchecked_ref());
        f.forget();
        let g = Closure::<dyn FnMut()>::new(close_events);
        let _ = win().add_event_listener_with_callback("pagehide", g.as_ref().unchecked_ref());
        g.forget();
    }
    // Ages ("3m ago") move even when nothing else does.
    interval(15_000, request_render);
    {
        let f = Closure::<dyn FnMut()>::new(|| {
            reload::retry_stale_reload();
            chat::on_visibility();
        });
        let _ =
            doc().add_event_listener_with_callback("visibilitychange", f.as_ref().unchecked_ref());
        let _ = win().add_event_listener_with_callback("pageshow", f.as_ref().unchecked_ref());
        f.forget();
    }
    // The service worker (web-static/sw.js): an offline page instead of the browser's error page.
    let nav = win().navigator();
    if js_sys::Reflect::has(&nav, &"serviceWorker".into()).unwrap_or(false) {
        let p = nav.service_worker().register("/sw.js");
        let noop = Closure::<dyn FnMut(JsValue)>::new(|_| {});
        let _ = p.catch(&noop);
        noop.forget();
    }
    // Old links (#settings) still work.
    if win().location().hash().unwrap_or_default() == "#settings" {
        go("#/settings");
    }
    render();
}

pub fn interval(ms: i32, f: impl Fn() + 'static) -> i32 {
    let c = Closure::<dyn FnMut()>::new(f);
    let id = win()
        .set_interval_with_callback_and_timeout_and_arguments_0(c.as_ref().unchecked_ref(), ms)
        .unwrap_or(0);
    c.forget();
    id
}

fn listen_hash() {
    let f = Closure::<dyn FnMut()>::new(|| {
        media_viewer::close_on_route_change();
        let r = current_route();
        with(|a| a.route = r);
        route_changed();
        request_render();
    });
    let _ = win().add_event_listener_with_callback("hashchange", f.as_ref().unchecked_ref());
    f.forget();
}

/// Effects of a route change (`main.tsx` useEffect on the route, mounts of routed views).
fn route_changed() {
    let r = with(|a| a.route.clone());
    if let Route::Term(Some(n)) = &r {
        with(|a| a.last_term = Some(n.clone()));
        ls_set("np-term", n);
    }
    if matches!(r, Route::Boss | Route::Overview) {
        ls_set("np-home", r.view());
    }
}

fn listen_media() {
    for q in ["(min-width: 900px)", "(min-width: 1200px)"] {
        let Ok(Some(mq)) = win().match_media(q) else {
            continue;
        };
        let f = Closure::<dyn FnMut()>::new(move || {
            let (d, w) = (media("(min-width: 900px)"), media("(min-width: 1200px)"));
            with(|a| {
                a.desk = d;
                a.wide = w;
            });
            request_render();
        });
        let _ = mq.add_event_listener_with_callback("change", f.as_ref().unchecked_ref());
        f.forget();
    }
}

fn listen_global_keys() {
    let f = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(|e: web_sys::KeyboardEvent| {
        if media_viewer::handle_keydown(&e) {
            return;
        }
        if e.key() != "Escape" {
            return;
        }
        // Escape closes the worker, usage, device, or scheduled detail sheet.
        let (sh, ush, dsh, sched_sh) = with(|a| {
            (
                a.sheet.current.is_some(),
                a.overview.usage.selected.is_some(),
                a.overview.devices.selected.is_some(),
                a.scheduled.selected.is_some(),
            )
        });
        if sh {
            sheet::close();
            request_render();
        } else if ush {
            usage::close();
        } else if dsh {
            devices::close();
        } else if sched_sh {
            scheduled::close();
        }
    });
    let _ = win().add_event_listener_with_callback("keydown", f.as_ref().unchecked_ref());
    f.forget();
}

/// Visible height without the soft keyboard; inside the Android app the insets come from the
/// app (`perchApp.insets()` and `window.perchInsets(...)`) instead of env(safe-area-*).
fn track_viewport() {
    thread_local! {
        static INSETS: RefCell<Option<crate::json::Value>> = const { RefCell::new(None) };
    }
    fn set() {
        let w = win();
        let root = doc().document_element().expect("html");
        let root: &web_sys::HtmlElement = root.unchecked_ref();
        let inner = w
            .inner_height()
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let vv = w.visual_viewport();
        let hgt = vv.as_ref().map(|v| v.height()).unwrap_or(inner);
        let app = INSETS.with(|i| i.borrow().clone());
        let num = |k: &str| {
            app.as_ref()
                .and_then(|a| a.get(k))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
        };
        let kb = num("kb");
        let vh = if kb > 0.0 { hgt.min(inner - kb) } else { hgt };
        let st = root.style();
        let _ = st.set_property("--vh", &crate::fmt::px(vh));
        let kb_open = kb > 0.0 || (vv.is_some() && inner - hgt > 120.0);
        let _ = root.class_list().toggle_with_force("kb", kb_open);
        if app.is_some() {
            let _ = st.set_property("--safe-t", &crate::fmt::px(num("t")));
            let _ = st.set_property(
                "--safe-b",
                &crate::fmt::px(if kb > 0.0 { 0.0 } else { num("b") }),
            );
            let _ = st.set_property("--safe-l", &crate::fmt::px(num("l")));
            let _ = st.set_property("--safe-r", &crate::fmt::px(num("r")));
        }
    }
    if perch_app().is_some() {
        if let Some(v) = app_call("insets", &[])
            .and_then(|v| v.as_string())
            .and_then(|s| crate::json::parse(&s).ok())
        {
            INSETS.with(|i| *i.borrow_mut() = Some(v));
        }
        let f = Closure::<dyn FnMut(JsValue)>::new(|i: JsValue| {
            let v = js_sys::JSON::stringify(&i)
                .ok()
                .and_then(|s| s.as_string())
                .and_then(|s| crate::json::parse(&s).ok());
            INSETS.with(|x| *x.borrow_mut() = v);
            set();
        });
        let _ = js_sys::Reflect::set(&win(), &"perchInsets".into(), &f.into_js_value());
    }
    set();
    if let Some(vv) = win().visual_viewport() {
        let f = Closure::<dyn FnMut()>::new(set);
        let _ = vv.add_event_listener_with_callback("resize", f.as_ref().unchecked_ref());
        f.forget();
        let g = Closure::<dyn FnMut()>::new(|| win().scroll_to_with_x_and_y(0.0, 0.0));
        let _ = vv.add_event_listener_with_callback("scroll", g.as_ref().unchecked_ref());
        g.forget();
    }
}

struct Stream {
    es: EventSource,
    _state: Closure<dyn FnMut(MessageEvent)>,
    _patch: Closure<dyn FnMut(MessageEvent)>,
    _err: Closure<dyn FnMut()>,
}

thread_local! {
    static STREAM: RefCell<Option<Stream>> = const { RefCell::new(None) };
}

/// The live state stream (perch-web `stream.rs`): `state` is the whole live snapshot, `patch`
/// changes it. EventSource reconnects by itself (and the new connection starts with `state`);
/// errors only mark us offline. A no-op while connected or while the page is hidden.
fn connect_events() {
    if hidden() || STREAM.with(|s| s.borrow().is_some()) {
        return;
    }
    let Ok(es) = EventSource::new("/api/events") else {
        return;
    };
    let on_state = Closure::<dyn FnMut(MessageEvent)>::new(|e: MessageEvent| {
        let Some(data) = e.data().as_string() else { return };
        match crate::json::parse(&data) {
            Ok(v) => took(Some(v), None),
            Err(err) => console_warn(&format!("perch: bad state event: {err}")),
        }
    });
    let on_patch = Closure::<dyn FnMut(MessageEvent)>::new(|e: MessageEvent| {
        let Some(data) = e.data().as_string() else { return };
        match crate::json::parse(&data) {
            Ok(p) => took(None, Some(p)),
            Err(err) => console_warn(&format!("perch: bad patch event: {err}")),
        }
    });
    let on_err = Closure::<dyn FnMut()>::new(|| {
        with(|a| a.online = false);
        request_render();
    });
    let _ = es.add_event_listener_with_callback("state", on_state.as_ref().unchecked_ref());
    let _ = es.add_event_listener_with_callback("patch", on_patch.as_ref().unchecked_ref());
    es.set_onerror(Some(on_err.as_ref().unchecked_ref()));
    STREAM.with(|s| *s.borrow_mut() = Some(Stream { es, _state: on_state, _patch: on_patch, _err: on_err }));
}

fn close_events() {
    if let Some(s) = STREAM.with(|s| s.borrow_mut().take()) {
        s.es.close();
    }
}

/// A `state` (whole snapshot) or a `patch` (on top of the last one) from the stream.
fn took(state: Option<crate::json::Value>, patch: Option<crate::json::Value>) {
    let ok = with(|a| {
        match (state, patch) {
            (Some(v), _) => a.snap_val = Some(v),
            (None, Some(p)) => match a.snap_val.as_mut() {
                Some(v) => crate::json::apply_patch(v, p),
                None => return false, // a patch before any state: wait for the next connection's state
            },
            _ => return false,
        }
        rebuild(a)
    });
    if !ok {
        return;
    }
    let (version, stale) = with(|a| (a.snap.as_ref().and_then(|s| s.version.clone()), a.stale));
    if version.is_some() {
        let notice = if stale { reload::reload_page(!hidden()) } else { String::new() };
        with(|a| a.reload_notice = notice);
    }
    request_render();
}

/// Rebuild `snap` from `snap_val`.
pub fn rebuild(a: &mut App) -> bool {
    let Some(v) = a.snap_val.clone() else { return false };
    let snap = match <Snapshot as crate::json::FromJson>::from_json(v) {
        Ok(s) => s,
        Err(err) => {
            console_warn(&format!("perch: bad state: {err}"));
            return false;
        }
    };
    SKEW.with(|s| s.set(snap.now - date_now()));
    a.online = true;
    if let Some(v) = &snap.version {
        let loaded = a.loaded_version.get_or_insert_with(|| v.clone()).clone();
        a.stale = *v != loaded;
    }
    a.snap = Some(Rc::new(snap));
    true
}

fn render() {
    let tree = with(view);
    ROOT.with(|r| {
        if let Some(root) = r.borrow_mut().as_mut() {
            root.render(tree);
        }
    });
    with(|a| {
        a.overview.sweep();
        a.sheet.sweep();
        a.reviews.sweep();
    });
    let n = with(|a| {
        a.snap
            .as_ref()
            .map(|s| s.questions.len() + s.approvals.as_ref().map_or(0, |x| x.len()))
            .unwrap_or(0)
    });
    doc().set_title(&if n > 0 {
        format!("({n}) perch")
    } else {
        "perch".into()
    });
}

// ------------------------------------------------------------------ shell views

fn badge(n: usize, needs: bool) -> VNode {
    when(n > 0, || {
        h("span")
            .class(if needs { "badge needs" } else { "badge" })
            .txt(n.to_string())
            .into()
    })
}

fn rail(a: &mut App, s: &Snapshot, view: &str, term: Option<&str>) -> VNode {
    let needs = s.questions.len() + s.reviews.as_ref().map_or(0, |r| r.len());
    let approvals = approvals::open_count(a, s);
    let sched_new = scheduled::badge_count(a, s, view == "scheduled");
    let unread = a.unread.unread;
    let wide = a.wide;
    let nav = |href: &str, on: bool, ic: &str, label: &str, b: VNode| -> VNode {
        h("a")
            .class(format!("nav {}", if on { "on" } else { "" }))
            .href(href)
            .child(icon(ic, 18))
            .txt(label)
            .child(b)
            .into()
    };
    h("nav")
        .class("rail")
        .child(
            h("a")
                .class("logo")
                .href("#/overview")
                .txt("perch")
                .child(h("b").txt(".")),
        )
        .child(nav(
            "#/overview",
            view == "overview" || (wide && view == "boss"),
            "grid",
            "Overview",
            badge(needs, true),
        ))
        .child(when(!wide, || {
            nav(
                "#/boss",
                view == "boss",
                "chat",
                "Boss",
                badge(unread, false),
            )
        }))
        .child(nav(
            "#/scheduled",
            view == "scheduled",
            "clock",
            "Scheduled",
            badge(sched_new, sched_new > 0),
        ))
        .child(nav(
            "#/approvals",
            view == "approvals",
            "finger",
            "Approvals",
            badge(approvals, true),
        ))
        .child(nav(
            "#/settings",
            view == "settings",
            "gear",
            "Settings",
            VNode::Empty,
        ))
        .child(h("div").class("rail-h").txt("Terminals"))
        .child(devices::session_list(
            s,
            if view == "term" { term } else { None },
            None,
        ))
        .into()
}

fn tabs(a: &mut App, s: &Snapshot, view: &str, term: Option<&str>) -> VNode {
    let needs = s.questions.len() + s.reviews.as_ref().map_or(0, |r| r.len());
    let unread = a.unread.unread;
    let approvals = approvals::open_count(a, s);
    let sched_new = scheduled::badge_count(a, s, view == "scheduled");
    let tab = |to: String, v: &str, ic: &str, label: &str, b: VNode| -> VNode {
        h("a")
            .class(format!("tab {}", if view == v { "on" } else { "" }))
            .href(to)
            .child(h("span").class("ti").child(icon(ic, 22)).child(b))
            .child(h("span").txt(label))
            .into()
    };
    h("nav")
        .class("tabs")
        .child(tab(
            "#/boss".into(),
            "boss",
            "chat",
            "Boss",
            if unread > 0 && view != "boss" {
                badge(unread, false)
            } else {
                VNode::Empty
            },
        ))
        .child(tab(
            "#/overview".into(),
            "overview",
            "grid",
            "Overview",
            badge(needs, true),
        ))
        .child(tab(
            "#/scheduled".into(),
            "scheduled",
            "clock",
            "Scheduled",
            badge(sched_new, sched_new > 0),
        ))
        .child(tab(
            "#/approvals".into(),
            "approvals",
            "finger",
            "Approvals",
            badge(approvals, true),
        ))
        .child(tab(
            term.map(term_href).unwrap_or_else(|| "#/t".into()),
            "term",
            "term",
            "Terminal",
            VNode::Empty,
        ))
        .into()
}

fn term_picker(s: &Snapshot) -> VNode {
    h("div")
        .class("view picker")
        .child(
            h("header")
                .class("vh")
                .child(h("h1").txt("Terminals"))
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
                .child(
                    h("p")
                        .class("hint")
                        .txt("Open any tmux session. Your laptop's view of it keeps its size."),
                )
                .child(devices::session_list(s, None, None)),
        )
        .into()
}

fn view(a: &mut App) -> VNode {
    let Some(s) = a.snap.clone() else {
        return h("div")
            .class("boot")
            .txt("perch")
            .child(h("b").txt("."))
            .child(h("small").txt(if a.online { "loading" } else { "connecting…" }))
            .into();
    };
    let r = a.route.clone();
    let (desk, wide) = (a.desk, a.wide);
    // The chat is on screen: on a phone on #/boss, on a wide screen always (docked).
    let chat_visible = wide || r == Route::Boss;
    if a.unread.count(&s.chat, chat_visible && !hidden()) {
        ls_set("np-seen", &crate::fmt::num(a.unread.seen));
    }
    scheduled::sync_seen(a, &s, r == Route::Scheduled && !hidden());

    // The last opened terminal stays connected (hidden) while other views show.
    let term_name = r
        .term_name()
        .map(String::from)
        .or_else(|| a.last_term.clone());
    let keep = term_name.filter(|n| term_exists(&s, n));

    let main: VNode = match &r {
        Route::Settings => settings::view(a),
        Route::Approvals => approvals::view(a, &s),
        Route::Scheduled => scheduled::view(a, &s),
        Route::Term(None) => term_picker(&s),
        Route::Term(Some(n)) if !term_exists(&s, n) => h("div")
            .class("view")
            .child(
                h("div").class("pad").child(
                    h("div")
                        .class("empty")
                        .child(icon("term", 34))
                        .child(h("h2").txt(format!("No session “{n}”")))
                        .child(h("p").txt("It has ended or was renamed."))
                        .child(h("a").class("btn").href("#/t").txt("Pick another")),
                ),
            )
            .into(),
        Route::Boss if !wide => chat::view(a, &s, false, true),
        Route::Term(_) => VNode::Empty,
        _ => overview::view(a, &s, desk),
    };
    let term_view = match &keep {
        Some(k) => termview::view(a, &s, k, r.term_name() == Some(k.as_str()), desk),
        None => {
            termview::release(a);
            VNode::Empty
        }
    };
    let view_name = r.view();
    let term_route = r.term_name();
    let offline = !a.online;
    let notice = a.reload_notice.clone();
    let host = s.host.clone().unwrap_or_else(|| "the server".into());
    h("div")
        .class(format!(
            "app {} {} {}",
            if desk { "desk" } else { "phone" },
            if wide { "wide" } else { "" },
            if offline { "offline" } else { "" }
        ))
        .child(when(desk, || rail(a, &s, view_name, term_route)))
        .child(h("main").class("main").child(main).child(term_view))
        .child(when(wide, || {
            let questions = view_name != "overview" && view_name != "boss";
            h("aside")
                .class("dock")
                .child(chat::view(a, &s, true, questions))
                .into()
        }))
        .child(when(!desk, || tabs(a, &s, view_name, keep.as_deref())))
        .child(sheet::view(a, &s))
        .child(usage::sheet_view(a, &s))
        .child(devices::sheet_view(a, &s))
        .child(scheduled::sheet_view(a, &s))
        .child(media_viewer::view(a))
        .child(if offline {
            h("div")
                .class("offline-bar")
                .txt(format!("reconnecting to {host}…"))
                .into()
        } else if !notice.is_empty() {
            h("div")
                .class("offline-bar reload-notice")
                .attr("role", "status")
                .txt(format!("Update available. {notice} "))
                .child(
                    h("button")
                        .typ("button")
                        .class("link")
                        .txt("Retry reload")
                        .click(|_| reload::retry_stale_reload()),
                )
                .into()
        } else {
            VNode::Empty
        })
        .into()
}

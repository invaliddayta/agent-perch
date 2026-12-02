//! Full-screen media viewer for review images/videos and chat image lightbox.
//! Supports pinch-zoom + pan (touch), wheel/double-click zoom + drag pan (desktop),
//! swipe-down / Esc / X / back-gesture close, prev/next arrows & horizontal swipe across
//! a review's image/video files, native Fullscreen API with `webkitEnterFullscreen` fallback,
//! video playback-position continuity, and video timestamp comments.

use super::app::{App, with};
use super::dom::{El, VNode, h, request_render};
use super::reviews;
use super::ui::icon;
use super::util::*;
use crate::fmt::fixed;
use crate::media_zoom::{
    SwipeAxis, SwipeOutcome, ZoomState, detect_swipe_axis, double_tap_target, eval_swipe_release,
    fit_image_box, fmt_video_time, review_gallery_indices, rubber_band,
};
use std::cell::{Cell, RefCell};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{
    AddEventListenerOptions, Element, Event, EventTarget, HtmlElement, KeyboardEvent, MouseEvent,
    PointerEvent, WheelEvent,
};

#[derive(Clone)]
pub struct MediaItem {
    pub src: String,
    pub name: String,
    pub is_video: bool,
    pub review: Option<(String, usize)>,
}

#[derive(Clone, Copy)]
pub struct VideoCarry {
    pub time: f64,
    pub was_playing: bool,
    pub muted: bool,
    pub volume: f64,
    pub rate: f64,
    pub request_native_fs: bool,
}

pub struct MediaViewer {
    pub items: Vec<MediaItem>,
    pub pos: usize,
    pub carry: Option<VideoCarry>,
}

const IMG_STAGE_EVENTS: [&str; 6] = [
    "wheel",
    "dblclick",
    "pointerdown",
    "pointermove",
    "pointerup",
    "pointercancel",
];

enum StageHook {
    None,
    Image {
        stage: EventTarget,
        img: EventTarget,
        cb: Closure<dyn FnMut(Event)>,
    },
    Video {
        vid: EventTarget,
        cb: Closure<dyn FnMut(Event)>,
    },
}

impl StageHook {
    fn clear(&mut self) {
        match std::mem::replace(self, StageHook::None) {
            StageHook::None => {}
            StageHook::Image { stage, img, cb } => {
                let f = cb.as_ref().unchecked_ref();
                for ev in IMG_STAGE_EVENTS {
                    let _ = stage.remove_event_listener_with_callback(ev, f);
                }
                let _ = img.remove_event_listener_with_callback("dragstart", f);
                let _ = img.remove_event_listener_with_callback("load", f);
                let _ = win().remove_event_listener_with_callback("resize", f);
            }
            StageHook::Video { vid, cb } => {
                let _ = vid.remove_event_listener_with_callback(
                    "timeupdate",
                    cb.as_ref().unchecked_ref(),
                );
            }
        }
    }
}

thread_local! {
    static HISTORY_SEQ: Cell<u32> = const { Cell::new(0) };
    static ACTIVE_SEQ: Cell<u32> = const { Cell::new(0) };
    static NATIVE_FS_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static ACTIVE_ZOOM: RefCell<Option<ZoomCtrl>> = const { RefCell::new(None) };
    static ACTIVE_VIDEO: RefCell<Option<(Element, Option<(String, usize)>)>> = const { RefCell::new(None) };
    static STAGE_HOOK: RefCell<StageHook> = const { RefCell::new(StageHook::None) };
    static STAGE_GEN: Cell<u32> = const { Cell::new(0) };
    static RAF_ID: Cell<Option<i32>> = const { Cell::new(None) };
    static RAF_CB: RefCell<Option<Closure<dyn FnMut(f64)>>> = const { RefCell::new(None) };
}

fn cancel_zoom_raf() {
    if let Some(id) = RAF_ID.with(|r| r.take()) {
        let _ = win().cancel_animation_frame(id);
    }
}

fn schedule_zoom_frame() {
    if RAF_ID.with(|r| r.get().is_some()) {
        return;
    }
    RAF_CB.with(|slot| {
        let mut slot = slot.borrow_mut();
        let cb = slot.get_or_insert_with(|| {
            Closure::<dyn FnMut(f64)>::new(|_ts: f64| {
                RAF_ID.with(|r| r.set(None));
                ACTIVE_ZOOM.with(|z| {
                    if let Some(ctrl) = z.borrow_mut().as_mut() {
                        ctrl.flush_dom();
                    }
                });
            })
        });
        if let Ok(id) = win().request_animation_frame(cb.as_ref().unchecked_ref()) {
            RAF_ID.with(|r| r.set(Some(id)));
        }
    });
}

pub fn is_open() -> bool {
    with(|a| a.lightbox.is_some())
}

// ------------------------------------------------------------------ tiny JS property helpers

fn get_prop(o: &JsValue, k: &str) -> JsValue {
    js_sys::Reflect::get(o, &k.into()).unwrap_or(JsValue::UNDEFINED)
}

fn set_prop(o: &JsValue, k: &str, v: &JsValue) {
    let _ = js_sys::Reflect::set(o, &k.into(), v);
}

fn get_f64(o: &JsValue, k: &str, def: f64) -> f64 {
    get_prop(o, k).as_f64().unwrap_or(def)
}

fn get_bool(o: &JsValue, k: &str) -> bool {
    get_prop(o, k).as_bool().unwrap_or(false)
}

fn call0(o: &JsValue, k: &str) -> bool {
    if let Ok(f) = get_prop(o, k).dyn_into::<js_sys::Function>()
        && let Ok(res) = f.call0(o)
    {
        if let Ok(pr) = res.dyn_into::<js_sys::Promise>() {
            let noop = Closure::<dyn FnMut(JsValue)>::new(|_| {});
            let _ = pr.catch(&noop);
            noop.forget();
        }
        return true;
    }
    false
}

fn call_any(o: &JsValue, keys: &[&str]) -> bool {
    keys.iter().any(|k| call0(o, k))
}

// ------------------------------------------------------------------ native Fullscreen & history

fn fullscreen_element() -> Option<Element> {
    let d: JsValue = doc().into();
    for k in ["fullscreenElement", "webkitFullscreenElement"] {
        let v = get_prop(&d, k);
        if !v.is_null()
            && !v.is_undefined()
            && let Ok(el) = v.dyn_into::<Element>()
        {
            return Some(el);
        }
    }
    None
}

fn supports_container_fullscreen() -> bool {
    let d: JsValue = doc().into();
    for k in ["fullscreenEnabled", "webkitFullscreenEnabled"] {
        if let Some(b) = get_prop(&d, k).as_bool() {
            if !b {
                return false;
            }
            break;
        }
    }
    let Some(root) = doc().document_element() else {
        return false;
    };
    let r: JsValue = root.into();
    get_prop(&r, "requestFullscreen").is_function()
        || get_prop(&r, "webkitRequestFullscreen").is_function()
}

fn request_native_fullscreen(el: &Element) -> bool {
    call_any(el.as_ref(), &["requestFullscreen", "webkitRequestFullscreen"])
}

fn exit_native_fullscreen() {
    let d: JsValue = doc().into();
    let _ = call_any(&d, &["exitFullscreen", "webkitExitFullscreen"]);
}

fn push_viewer_history() {
    if ACTIVE_SEQ.with(Cell::get) != 0 {
        return;
    }
    let seq = HISTORY_SEQ.with(|s| {
        let n = s.get().wrapping_add(1).max(1);
        s.set(n);
        n
    });
    if let Ok(h) = win().history() {
        let state = js_sys::Object::new();
        set_prop(&state, "perchFs", &JsValue::from_f64(seq as f64));
        let href = win().location().href().ok();
        if h.push_state_with_url(&state, "", href.as_deref()).is_ok() {
            ACTIVE_SEQ.with(|a| a.set(seq));
        }
    }
}

fn pop_viewer_history() {
    if ACTIVE_SEQ.with(|a| a.replace(0)) != 0
        && let Ok(h) = win().history()
    {
        let _ = h.back();
    }
}

pub fn install_global_listeners() {
    let cb = Closure::<dyn FnMut(Event)>::new(|e: Event| {
        if e.type_() == "popstate" {
            let seq = ACTIVE_SEQ.with(Cell::get);
            if seq == 0 || !is_open() {
                return;
            }
            let cur = get_f64(&get_prop(e.as_ref(), "state"), "perchFs", 0.0) as u32;
            if cur != seq {
                close_inner(false, true);
            }
        } else if fullscreen_element().is_some() {
            if is_open() {
                NATIVE_FS_ACTIVE.with(|f| f.set(true));
            }
        } else if NATIVE_FS_ACTIVE.with(|f| f.replace(false)) && is_open() {
            close_inner(true, true);
        }
    });
    let _ = win().add_event_listener_with_callback("popstate", cb.as_ref().unchecked_ref());
    for ev in ["fullscreenchange", "webkitfullscreenchange"] {
        let _ = doc().add_event_listener_with_callback(ev, cb.as_ref().unchecked_ref());
    }
    cb.forget();
}

// ------------------------------------------------------------------ open / close / navigate

fn capture_inline_video(
    review_id: &str,
    file_index: usize,
    request_native_fs: bool,
) -> Option<VideoCarry> {
    let vid = by_id(&reviews::video_dom_id(review_id, file_index))?;
    let v: &JsValue = vid.as_ref();
    let carry = VideoCarry {
        time: get_f64(v, "currentTime", 0.0),
        was_playing: !get_bool(v, "paused"),
        muted: get_bool(v, "muted"),
        volume: get_f64(v, "volume", 1.0),
        rate: get_f64(v, "playbackRate", 1.0),
        request_native_fs,
    };
    let _ = call0(v, "pause");
    Some(carry)
}

fn seek_video(el: &Element, t: f64) {
    if !t.is_finite() || t <= 0.0 {
        return;
    }
    let v: &JsValue = el.as_ref();
    if get_f64(v, "readyState", 0.0) >= 1.0 {
        set_prop(v, "currentTime", &JsValue::from_f64(t));
        return;
    }
    let el2 = el.clone();
    let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
        let v2: &JsValue = el2.as_ref();
        if (get_f64(v2, "currentTime", 0.0) - t).abs() > 0.25 {
            set_prop(v2, "currentTime", &JsValue::from_f64(t));
        }
    });
    let opts = AddEventListenerOptions::new();
    opts.set_once(true);
    let _ = el.add_event_listener_with_callback_and_add_event_listener_options(
        "loadedmetadata",
        cb.as_ref().unchecked_ref(),
        &opts,
    );
    cb.forget();
}

fn sync_active_video(resume_inline: bool) {
    let Some((fs_vid, review)) = ACTIVE_VIDEO.with(|v| v.borrow_mut().take()) else {
        return;
    };
    let fv: &JsValue = fs_vid.as_ref();
    let t = get_f64(fv, "currentTime", 0.0);
    let was_playing = !get_bool(fv, "paused");
    let _ = call0(fv, "pause");
    let Some((rev_id, file_index)) = review else {
        return;
    };
    let Some(inline) = by_id(&reviews::video_dom_id(&rev_id, file_index)) else {
        return;
    };
    if t.is_finite() && t > 0.0 {
        let needs_load = get_f64(inline.as_ref(), "readyState", 0.0) < 1.0;
        seek_video(&inline, t);
        if needs_load {
            let _ = call0(inline.as_ref(), "load");
        }
    }
    if resume_inline && was_playing {
        let _ = call0(inline.as_ref(), "play");
    }
}

fn open_viewer(items: Vec<MediaItem>, pos: usize, carry: Option<VideoCarry>) {
    let was_open = is_open();
    if was_open {
        sync_active_video(false);
    }
    with(|a| a.lightbox = Some(MediaViewer { items, pos, carry }));
    if !was_open {
        push_viewer_history();
    }
    request_render();
}

pub fn open_image(src: String) {
    open_viewer(
        vec![MediaItem {
            src,
            name: String::new(),
            is_video: false,
            review: None,
        }],
        0,
        None,
    );
}

pub fn open_review(review_id: &str, file_index: usize, try_native_fs: bool) {
    let items: Vec<MediaItem> = with(|a| {
        let Some(rev) = a
            .snap
            .as_ref()
            .and_then(|s| s.reviews.as_ref())
            .and_then(|rs| rs.iter().find(|r| r.id == review_id))
        else {
            return Vec::new();
        };
        review_gallery_indices(rev)
            .into_iter()
            .map(|idx| {
                let f = &rev.files[idx];
                MediaItem {
                    src: format!("/api/reviews/{review_id}/{idx}"),
                    name: f.name.clone(),
                    is_video: f.kind == "video",
                    review: Some((review_id.to_string(), idx)),
                }
            })
            .collect()
    });
    let Some(pos) = items
        .iter()
        .position(|it| it.review.as_ref().is_some_and(|(_, idx)| *idx == file_index))
    else {
        return;
    };

    if items[pos].is_video
        && try_native_fs
        && !supports_container_fullscreen()
        && let Some(inline) = by_id(&reviews::video_dom_id(review_id, file_index))
        && get_f64(inline.as_ref(), "readyState", 0.0) >= 1.0
        && call0(inline.as_ref(), "webkitEnterFullscreen")
    {
        return;
    }

    let carry = if items[pos].is_video {
        Some(
            capture_inline_video(review_id, file_index, try_native_fs).unwrap_or(VideoCarry {
                time: 0.0,
                was_playing: false,
                muted: false,
                volume: 1.0,
                rate: 1.0,
                request_native_fs: try_native_fs,
            }),
        )
    } else {
        None
    };

    open_viewer(items, pos, carry);
}

pub fn step(delta: isize) {
    let next = with(|a| {
        let v = a.lightbox.as_ref()?;
        let len = v.items.len() as isize;
        let target = v.pos as isize + delta;
        if len <= 1 || target < 0 || target >= len {
            return None;
        }
        let target = target as usize;
        Some((target, v.items[target].clone()))
    });
    let Some((target, item)) = next else {
        return;
    };
    sync_active_video(false);
    cancel_zoom_raf();
    ACTIVE_ZOOM.with(|z| *z.borrow_mut() = None);
    let carry = if item.is_video {
        item.review
            .as_ref()
            .and_then(|(rid, idx)| capture_inline_video(rid, *idx, false))
    } else {
        None
    };
    with(|a| {
        if let Some(v) = a.lightbox.as_mut() {
            v.pos = target;
            v.carry = carry;
        }
    });
    request_render();
}

pub fn close() {
    close_inner(true, true);
}

pub fn close_on_route_change() {
    if is_open() {
        close_inner(false, false);
    }
}

fn close_inner(pop_history: bool, resume_inline: bool) {
    sync_active_video(resume_inline);
    cancel_zoom_raf();
    ACTIVE_ZOOM.with(|z| *z.borrow_mut() = None);
    STAGE_HOOK.with(|l| l.borrow_mut().clear());
    NATIVE_FS_ACTIVE.with(|f| f.set(false));
    if fullscreen_element().is_some() {
        exit_native_fullscreen();
    }
    let was_open = with(|a| a.lightbox.take().is_some());
    if pop_history {
        pop_viewer_history();
    } else {
        ACTIVE_SEQ.with(|a| a.set(0));
    }
    if was_open {
        request_render();
    }
}

pub fn handle_keydown(e: &KeyboardEvent) -> bool {
    if !is_open() {
        return false;
    }
    match e.key().as_str() {
        "Escape" => close(),
        "ArrowLeft" => step(-1),
        "ArrowRight" => step(1),
        "+" | "=" => zoom_by(1.35),
        "-" | "_" => zoom_by(1.0 / 1.35),
        "0" => zoom_reset(),
        _ => return false,
    }
    e.prevent_default();
    true
}

pub fn zoom_by(factor: f64) {
    let mut changed = false;
    ACTIVE_ZOOM.with(|z| {
        if let Some(ctrl) = z.borrow_mut().as_mut() {
            let (sw, sh, bw, bh) = ctrl.dims();
            let target = ctrl.zoom.scale * factor;
            ctrl.zoom
                .zoom_around(target, 0.0, 0.0, 0.0, 0.0, sw, sh, bw, bh);
            changed = true;
        }
    });
    if changed {
        schedule_zoom_frame();
    }
}

pub fn zoom_reset() {
    let mut changed = false;
    ACTIVE_ZOOM.with(|z| {
        if let Some(ctrl) = z.borrow_mut().as_mut() {
            ctrl.zoom.reset();
            ctrl.dismiss_y = 0.0;
            ctrl.swipe_x = 0.0;
            changed = true;
        }
    });
    if changed {
        schedule_zoom_frame();
    }
}

pub fn zoom_pill_click() {
    let mut changed = false;
    ACTIVE_ZOOM.with(|z| {
        if let Some(ctrl) = z.borrow_mut().as_mut() {
            ctrl.dismiss_y = 0.0;
            ctrl.swipe_x = 0.0;
            if ctrl.zoom.is_zoomed() {
                ctrl.zoom.reset();
                changed = true;
            } else {
                let native_rel = 1.0 / ctrl.native_at_fit.max(0.001);
                if native_rel >= 1.15 {
                    let (sw, sh, bw, bh) = ctrl.dims();
                    ctrl.zoom
                        .zoom_around(native_rel, 0.0, 0.0, 0.0, 0.0, sw, sh, bw, bh);
                    changed = true;
                }
            }
        }
    });
    if changed {
        schedule_zoom_frame();
    }
}

fn toggle_native_fs() {
    if fullscreen_element().is_some() {
        NATIVE_FS_ACTIVE.with(|f| f.set(false));
        exit_native_fullscreen();
        return;
    }
    if supports_container_fullscreen()
        && let Some(lb) = by_id("perch-lightbox")
        && request_native_fullscreen(&lb)
    {
        return;
    }
    ACTIVE_VIDEO.with(|v| {
        if let Some((vid, _)) = v.borrow().as_ref() {
            let _ = call0(vid.as_ref(), "webkitEnterFullscreen");
        }
    });
}

fn comment_at_timestamp() {
    let info = ACTIVE_VIDEO.with(|v| {
        v.borrow()
            .as_ref()
            .and_then(|(vid, rev)| Some((get_f64(vid.as_ref(), "currentTime", 0.0), rev.clone()?)))
    });
    let Some((secs, (rev_id, file_index))) = info else {
        return;
    };
    close_inner(true, false);
    reviews::insert_timestamp(&rev_id, file_index, secs);
}

// ------------------------------------------------------------------ zoom & gesture controller

#[derive(Default)]
struct AppliedDom {
    sized: bool,
    w_q: i32,
    h_q: i32,
    tx_q: i32,
    ty_q: i32,
    has_transform: bool,
    zoom_str: String,
    native_zoom_str: String,
    pan_str: String,
    base_str: String,
    zoomed: bool,
    dragging: bool,
    dismiss_alpha_q: i32,
    badge_pct: Option<u32>,
}

struct ZoomCtrl {
    stage: HtmlElement,
    img: HtmlElement,
    lb: HtmlElement,
    badge: Option<HtmlElement>,
    can_nav: bool,
    has_prev: bool,
    has_next: bool,
    stage_w: f64,
    stage_h: f64,
    stage_cx: f64,
    stage_cy: f64,
    nat_w: f64,
    nat_h: f64,
    dpr: f64,
    base_w: f64,
    base_h: f64,
    native_at_fit: f64,
    sized: bool,
    applied: AppliedDom,
    zoom: ZoomState,
    ptrs: [(i32, f64, f64); 2],
    nptr: usize,
    primary_id: Option<i32>,
    start_x: f64,
    start_y: f64,
    start_ms: f64,
    last_x: f64,
    last_y: f64,
    moved: bool,
    pinched: bool,
    axis: SwipeAxis,
    dismiss_y: f64,
    swipe_x: f64,
    last_tap_ms: f64,
    last_tap_x: f64,
    last_tap_y: f64,
    last_touch_ms: f64,
    down_on_backdrop: bool,
}

impl ZoomCtrl {
    fn new(
        stage: HtmlElement,
        img: HtmlElement,
        lb: HtmlElement,
        badge: Option<HtmlElement>,
        can_nav: bool,
        has_prev: bool,
        has_next: bool,
    ) -> Self {
        Self {
            stage,
            img,
            lb,
            badge,
            can_nav,
            has_prev,
            has_next,
            stage_w: 1.0,
            stage_h: 1.0,
            stage_cx: 0.0,
            stage_cy: 0.0,
            nat_w: 0.0,
            nat_h: 0.0,
            dpr: 1.0,
            base_w: 0.0,
            base_h: 0.0,
            native_at_fit: 1.0,
            sized: false,
            applied: AppliedDom {
                dismiss_alpha_q: -1,
                ..Default::default()
            },
            zoom: ZoomState::new(),
            ptrs: [(0, 0.0, 0.0); 2],
            nptr: 0,
            primary_id: None,
            start_x: 0.0,
            start_y: 0.0,
            start_ms: 0.0,
            last_x: 0.0,
            last_y: 0.0,
            moved: false,
            pinched: false,
            axis: SwipeAxis::None,
            dismiss_y: 0.0,
            swipe_x: 0.0,
            last_tap_ms: 0.0,
            last_tap_x: 0.0,
            last_tap_y: 0.0,
            last_touch_ms: 0.0,
            down_on_backdrop: false,
        }
    }

    fn upsert_ptr(&mut self, id: i32, x: f64, y: f64) {
        for p in &mut self.ptrs[..self.nptr] {
            if p.0 == id {
                p.1 = x;
                p.2 = y;
                return;
            }
        }
        if self.nptr < 2 {
            self.ptrs[self.nptr] = (id, x, y);
            self.nptr += 1;
        }
    }

    fn remove_ptr(&mut self, id: i32) {
        for i in 0..self.nptr {
            if self.ptrs[i].0 == id {
                if i == 0 && self.nptr == 2 {
                    self.ptrs[0] = self.ptrs[1];
                }
                self.nptr -= 1;
                return;
            }
        }
    }

    /// Read stage rect, natural image dimensions and DPR, and compute the fitted base size.
    /// Called only on mount, image `load`, and window `resize` (never during `pointermove`/`wheel`).
    fn measure(&mut self) {
        let r = self.stage.get_bounding_client_rect();
        if r.width() > 1.0 && r.height() > 1.0 {
            self.stage_w = r.width();
            self.stage_h = r.height();
            self.stage_cx = r.left() + r.width() * 0.5;
            self.stage_cy = r.top() + r.height() * 0.5;
        }
        let nw = get_f64(self.img.as_ref(), "naturalWidth", 0.0);
        let nh = get_f64(self.img.as_ref(), "naturalHeight", 0.0);
        let dpr = win().device_pixel_ratio();
        self.dpr = if dpr.is_finite() && dpr >= 1.0 { dpr } else { 1.0 };
        if nw > 0.0 && nh > 0.0 && self.stage_w > 1.0 && self.stage_h > 1.0 {
            self.nat_w = nw;
            self.nat_h = nh;
            let avail_w = (self.stage_w - 8.0).max(1.0);
            let avail_h = (self.stage_h - 8.0).max(1.0);
            let (bw, bh, native_at_fit, max_s) =
                fit_image_box(nw, nh, avail_w, avail_h, self.dpr);
            self.base_w = bw;
            self.base_h = bh;
            self.native_at_fit = native_at_fit;
            self.zoom.max_scale = max_s;
            self.sized = true;
            self.zoom.clamp(self.stage_w, self.stage_h, bw, bh);
        }
    }

    fn dims(&self) -> (f64, f64, f64, f64) {
        let bw = if self.sized {
            self.base_w
        } else {
            self.stage_w
        };
        let bh = if self.sized {
            self.base_h
        } else {
            self.stage_h
        };
        (self.stage_w, self.stage_h, bw, bh)
    }

    fn focal(&self, cx: f64, cy: f64) -> (f64, f64) {
        (cx - self.stage_cx, cy - self.stage_cy)
    }

    /// Commit dirty visual state to the DOM. Runs at most once per animation frame (plus initial mount/load).
    fn flush_dom(&mut self) {
        let tx = self.zoom.tx + self.swipe_x;
        let ty = self.zoom.ty + self.dismiss_y;
        let s = self.zoom.scale;

        if self.sized {
            if !self.applied.sized {
                let _ = self.img.class_list().add_1("sized");
                self.applied.sized = true;
            }
            let disp_w = self.base_w * s;
            let disp_h = self.base_h * s;
            let w_q = (disp_w * 10.0).round() as i32;
            let h_q = (disp_h * 10.0).round() as i32;
            if w_q != self.applied.w_q || h_q != self.applied.h_q {
                let st = self.img.style();
                let _ = st.set_property("width", &format!("{}px", fixed(disp_w, 1)));
                let _ = st.set_property("height", &format!("{}px", fixed(disp_h, 1)));
                self.applied.w_q = w_q;
                self.applied.h_q = h_q;
            }
            let tx_q = (tx * 10.0).round() as i32;
            let ty_q = (ty * 10.0).round() as i32;
            if tx_q == 0 && ty_q == 0 {
                if self.applied.has_transform {
                    let _ = self.img.style().remove_property("transform");
                    self.applied.has_transform = false;
                    self.applied.tx_q = 0;
                    self.applied.ty_q = 0;
                }
            } else if !self.applied.has_transform
                || tx_q != self.applied.tx_q
                || ty_q != self.applied.ty_q
            {
                let _ = self.img.style().set_property(
                    "transform",
                    &format!("translate3d({}px,{}px,0)", fixed(tx, 1), fixed(ty, 1)),
                );
                self.applied.has_transform = true;
                self.applied.tx_q = tx_q;
                self.applied.ty_q = ty_q;
            }
            let base_str = format!(
                "{},{}",
                self.base_w.round() as i64,
                self.base_h.round() as i64
            );
            if base_str != self.applied.base_str {
                let _ = self.lb.set_attribute("data-base", &base_str);
                self.applied.base_str = base_str;
            }
        }

        let zoom_str = fixed(s, 2);
        if zoom_str != self.applied.zoom_str {
            let _ = self.lb.set_attribute("data-zoom", &zoom_str);
            self.applied.zoom_str = zoom_str;
        }
        let native_ratio = if self.sized {
            s * self.native_at_fit
        } else {
            s
        };
        let native_zoom_str = fixed(native_ratio, 2);
        if native_zoom_str != self.applied.native_zoom_str {
            let _ = self.lb.set_attribute("data-native-zoom", &native_zoom_str);
            self.applied.native_zoom_str = native_zoom_str;
        }
        let pan_str = format!(
            "{},{}",
            self.zoom.tx.round() as i64,
            self.zoom.ty.round() as i64
        );
        if pan_str != self.applied.pan_str {
            let _ = self.lb.set_attribute("data-pan", &pan_str);
            self.applied.pan_str = pan_str;
        }

        let zoomed = self.zoom.is_zoomed();
        if zoomed != self.applied.zoomed {
            let _ = self.lb.class_list().toggle_with_force("zoomed", zoomed);
            self.applied.zoomed = zoomed;
        }
        let dragging =
            self.primary_id.is_some() && (zoomed || self.axis != SwipeAxis::None);
        if dragging != self.applied.dragging {
            let _ = self.lb.class_list().toggle_with_force("dragging", dragging);
            self.applied.dragging = dragging;
        }

        let dismiss_alpha_q = if self.dismiss_y > 0.0 {
            let alpha = (1.0 - self.dismiss_y / 320.0).clamp(0.2, 1.0);
            (alpha * 100.0).round() as i32
        } else {
            -1
        };
        if dismiss_alpha_q != self.applied.dismiss_alpha_q {
            if dismiss_alpha_q >= 0 {
                let _ = self.lb.style().set_property(
                    "background",
                    &format!("rgba(0,0,0,{})", fixed(dismiss_alpha_q as f64 / 100.0, 2)),
                );
            } else {
                let _ = self.lb.style().remove_property("background");
            }
            self.applied.dismiss_alpha_q = dismiss_alpha_q;
        }

        if let Some(b) = &self.badge {
            let pct = (native_ratio * 100.0).round().max(1.0) as u32;
            if self.applied.badge_pct != Some(pct) {
                b.set_text_content(Some(&format!("{pct}%")));
                self.applied.badge_pct = Some(pct);
            }
        }
    }

    /// Handle a stage event; returns `(post-borrow action, needs_raf)`.
    fn on_event(&mut self, e: &Event) -> (SwipeOutcome, bool) {
        let etype = e.type_();
        match etype.as_str() {
            "load" => {
                self.measure();
                self.flush_dom();
                return (SwipeOutcome::None, false);
            }
            "resize" => {
                self.measure();
                return (SwipeOutcome::None, true);
            }
            "dragstart" => {
                e.prevent_default();
                return (SwipeOutcome::None, false);
            }
            _ => {}
        }
        if !self.sized {
            self.measure();
        }
        let (sw, sh, bw, bh) = self.dims();
        match etype.as_str() {
            "wheel" => {
                let w: &WheelEvent = e.unchecked_ref();
                w.prevent_default();
                if w.ctrl_key() || w.meta_key() {
                    let (fx, fy) = self.focal(w.client_x() as f64, w.client_y() as f64);
                    self.zoom
                        .wheel_zoom(w.delta_y(), w.delta_mode(), fx, fy, sw, sh, bw, bh);
                    return (SwipeOutcome::None, true);
                }
                let moved = self.zoom.wheel_pan(
                    w.delta_x(),
                    w.delta_y(),
                    w.delta_mode(),
                    w.shift_key(),
                    sw,
                    sh,
                    bw,
                    bh,
                );
                return (SwipeOutcome::None, moved);
            }
            "dblclick" => {
                let m: &MouseEvent = e.unchecked_ref();
                if date_now() - self.last_touch_ms >= 500.0 {
                    m.prevent_default();
                    let (fx, fy) = self.focal(m.client_x() as f64, m.client_y() as f64);
                    let target = double_tap_target(self.native_at_fit, self.zoom.max_scale);
                    self.zoom
                        .toggle_double_tap(target, fx, fy, sw, sh, bw, bh);
                    return (SwipeOutcome::None, true);
                }
            }
            "pointerdown" => {
                let p: &PointerEvent = e.unchecked_ref();
                let ptype = p.pointer_type();
                if ptype == "mouse" && p.button() != 0 {
                    return (SwipeOutcome::None, false);
                }
                let _ = self.stage.set_pointer_capture(p.pointer_id());
                let (x, y, now) = (p.client_x() as f64, p.client_y() as f64, date_now());
                if ptype == "touch" {
                    self.last_touch_ms = now;
                }
                self.upsert_ptr(p.pointer_id(), x, y);
                if self.nptr == 1 {
                    self.primary_id = Some(p.pointer_id());
                    self.start_x = x;
                    self.start_y = y;
                    self.last_x = x;
                    self.last_y = y;
                    self.start_ms = now;
                    self.moved = false;
                    self.pinched = false;
                    self.axis = SwipeAxis::None;
                    self.down_on_backdrop = e
                        .target()
                        .and_then(|t| t.dyn_into::<Element>().ok())
                        .is_some_and(|el| el == *self.stage.as_ref());
                } else {
                    self.pinched = true;
                    self.moved = true;
                    self.axis = SwipeAxis::None;
                    self.dismiss_y = 0.0;
                    self.swipe_x = 0.0;
                }
                return (SwipeOutcome::None, true);
            }
            "pointermove" => {
                let p: &PointerEvent = e.unchecked_ref();
                let (id, x, y) = (p.pointer_id(), p.client_x() as f64, p.client_y() as f64);
                if !self.ptrs[..self.nptr].iter().any(|q| q.0 == id) {
                    return (SwipeOutcome::None, false);
                }
                if self.nptr >= 2 {
                    let (id0, ox0, oy0) = self.ptrs[0];
                    let (id1, ox1, oy1) = self.ptrs[1];
                    self.upsert_ptr(id, x, y);
                    if id == id0 || id == id1 {
                        let (nx0, ny0) = if id == id0 { (x, y) } else { (ox0, oy0) };
                        let (nx1, ny1) = if id == id1 { (x, y) } else { (ox1, oy1) };
                        let old_d = ((ox1 - ox0).powi(2) + (oy1 - oy0).powi(2)).sqrt();
                        let new_d = ((nx1 - nx0).powi(2) + (ny1 - ny0).powi(2)).sqrt();
                        if old_d > 1.0 && new_d > 1.0 {
                            let (ofx, ofy) = self.focal((ox0 + ox1) * 0.5, (oy0 + oy1) * 0.5);
                            let (nfx, nfy) = self.focal((nx0 + nx1) * 0.5, (ny0 + ny1) * 0.5);
                            let target = self.zoom.scale * (new_d / old_d);
                            self.zoom
                                .zoom_around(target, ofx, ofy, nfx, nfy, sw, sh, bw, bh);
                        }
                        return (SwipeOutcome::None, true);
                    }
                    return (SwipeOutcome::None, false);
                }
                self.upsert_ptr(id, x, y);
                let (dx_step, dy_step) = (x - self.last_x, y - self.last_y);
                self.last_x = x;
                self.last_y = y;
                let (tdx, tdy) = (x - self.start_x, y - self.start_y);
                if tdx * tdx + tdy * tdy >= 36.0 {
                    self.moved = true;
                }
                if self.zoom.is_zoomed() {
                    self.zoom.pan_by(dx_step, dy_step, sw, sh, bw, bh);
                    return (SwipeOutcome::None, true);
                } else if p.pointer_type() == "touch" && !self.pinched {
                    if self.axis == SwipeAxis::None {
                        self.axis = detect_swipe_axis(tdx, tdy, self.can_nav);
                    }
                    match self.axis {
                        SwipeAxis::Dismiss => {
                            self.dismiss_y = tdy.max(0.0);
                            self.swipe_x = 0.0;
                            return (SwipeOutcome::None, true);
                        }
                        SwipeAxis::Navigate => {
                            self.swipe_x = rubber_band(tdx, self.has_prev, self.has_next);
                            self.dismiss_y = 0.0;
                            return (SwipeOutcome::None, true);
                        }
                        SwipeAxis::None => {}
                    }
                }
            }
            "pointerup" | "pointercancel" => {
                let p: &PointerEvent = e.unchecked_ref();
                let is_cancel = etype == "pointercancel";
                let (id, x, y, now) = (
                    p.pointer_id(),
                    p.client_x() as f64,
                    p.client_y() as f64,
                    date_now(),
                );
                self.remove_ptr(id);
                let mut action = SwipeOutcome::None;
                if self.nptr == 1 {
                    let (rem_id, rx, ry) = self.ptrs[0];
                    self.primary_id = Some(rem_id);
                    self.last_x = rx;
                    self.last_y = ry;
                } else if self.nptr == 0 {
                    if !is_cancel && self.axis != SwipeAxis::None {
                        action = eval_swipe_release(
                            self.axis,
                            x - self.start_x,
                            y - self.start_y,
                            now - self.start_ms,
                            self.has_prev,
                            self.has_next,
                        );
                    } else if !is_cancel && !self.moved && !self.pinched {
                        if self.down_on_backdrop && !self.zoom.is_zoomed() {
                            action = SwipeOutcome::Close;
                        } else if p.pointer_type() == "touch" {
                            let dt = now - self.last_tap_ms;
                            let (ddx, ddy) = (x - self.last_tap_x, y - self.last_tap_y);
                            if dt < 300.0 && ddx * ddx + ddy * ddy < 28.0 * 28.0 {
                                self.last_tap_ms = 0.0;
                                let (fx, fy) = self.focal(x, y);
                                let target =
                                    double_tap_target(self.native_at_fit, self.zoom.max_scale);
                                self.zoom
                                    .toggle_double_tap(target, fx, fy, sw, sh, bw, bh);
                            } else {
                                self.last_tap_ms = now;
                                self.last_tap_x = x;
                                self.last_tap_y = y;
                            }
                        }
                    }
                    self.primary_id = None;
                    self.axis = SwipeAxis::None;
                    self.dismiss_y = 0.0;
                    self.swipe_x = 0.0;
                }
                return (action, true);
            }
            _ => {}
        }
        (SwipeOutcome::None, false)
    }
}

// ------------------------------------------------------------------ VNode render

fn next_stage_gen() -> u32 {
    STAGE_GEN.with(|g| {
        let n = g.get().wrapping_add(1);
        g.set(n);
        n
    })
}

fn unmount_stage(gen_id: u32) {
    if STAGE_GEN.with(Cell::get) == gen_id {
        cancel_zoom_raf();
        ACTIVE_ZOOM.with(|z| *z.borrow_mut() = None);
        STAGE_HOOK.with(|h| h.borrow_mut().clear());
    }
}

fn mount_video(el: &Element, review: Option<(String, usize)>, carry: Option<VideoCarry>) {
    ACTIVE_VIDEO.with(|v| *v.borrow_mut() = Some((el.clone(), review)));

    if let Some(btn) = by_id("perch-lb-ts-label") {
        let init_t = carry.map(|c| c.time).unwrap_or(0.0);
        btn.set_text_content(Some(&format!(" {}", fmt_video_time(init_t))));
    }

    if let Some(c) = carry {
        let v: &JsValue = el.as_ref();
        set_prop(v, "muted", &JsValue::from_bool(c.muted));
        set_prop(v, "volume", &JsValue::from_f64(c.volume));
        set_prop(v, "playbackRate", &JsValue::from_f64(c.rate));
        seek_video(el, c.time);
        if c.was_playing {
            let _ = call0(v, "play");
        }
        if c.request_native_fs {
            if let Some(lb) = by_id("perch-lightbox")
                && supports_container_fullscreen()
            {
                let _ = request_native_fullscreen(&lb);
            } else {
                let _ = call0(v, "webkitEnterFullscreen");
            }
        }
    }

    let el2 = el.clone();
    let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
        if let Some(btn) = by_id("perch-lb-ts-label") {
            let t = get_f64(el2.as_ref(), "currentTime", 0.0);
            btn.set_text_content(Some(&format!(" {}", fmt_video_time(t))));
        }
    });
    let vid: EventTarget = el.clone().into();
    let _ = vid.add_event_listener_with_callback("timeupdate", cb.as_ref().unchecked_ref());
    STAGE_HOOK.with(|h| {
        h.borrow_mut().clear();
        *h.borrow_mut() = StageHook::Video { vid, cb };
    });
}

fn mount_image(el: &Element, can_nav: bool, has_prev: bool, has_next: bool) {
    let Ok(stage) = el.clone().dyn_into::<HtmlElement>() else {
        return;
    };
    let Some(img) = el
        .query_selector("img.lb-img")
        .ok()
        .flatten()
        .and_then(|e| e.dyn_into::<HtmlElement>().ok())
    else {
        return;
    };
    let Some(lb) = by_id("perch-lightbox").and_then(|e| e.dyn_into::<HtmlElement>().ok()) else {
        return;
    };
    let badge = by_id("perch-lb-zoom").and_then(|e| e.dyn_into::<HtmlElement>().ok());
    let st_t: EventTarget = stage.clone().into();
    let im_t: EventTarget = img.clone().into();
    let mut ctrl = ZoomCtrl::new(stage, img, lb, badge, can_nav, has_prev, has_next);
    ctrl.measure();
    ctrl.flush_dom();
    ACTIVE_ZOOM.with(|z| *z.borrow_mut() = Some(ctrl));

    let cb = Closure::<dyn FnMut(Event)>::new(|e: Event| {
        let (action, dirty) = ACTIVE_ZOOM.with(|z| {
            z.borrow_mut()
                .as_mut()
                .map_or((SwipeOutcome::None, false), |c| c.on_event(&e))
        });
        if dirty && action == SwipeOutcome::None {
            schedule_zoom_frame();
        }
        match action {
            SwipeOutcome::Close => close(),
            SwipeOutcome::Prev => step(-1),
            SwipeOutcome::Next => step(1),
            SwipeOutcome::None => {}
        }
    });
    let f = cb.as_ref().unchecked_ref();
    let opts = AddEventListenerOptions::new();
    opts.set_passive(false);
    let _ = st_t.add_event_listener_with_callback_and_add_event_listener_options("wheel", f, &opts);
    for ev in &IMG_STAGE_EVENTS[1..] {
        let _ = st_t.add_event_listener_with_callback(ev, f);
    }
    let _ = im_t.add_event_listener_with_callback("dragstart", f);
    let _ = im_t.add_event_listener_with_callback("load", f);
    let _ = win().add_event_listener_with_callback("resize", f);
    STAGE_HOOK.with(|h| {
        h.borrow_mut().clear();
        *h.borrow_mut() = StageHook::Image {
            stage: st_t,
            img: im_t,
            cb,
        };
    });
}

fn icon_btn(cls: &'static str, label: &'static str, title: &'static str, ic: &'static str, sz: u32) -> El {
    h("button")
        .typ("button")
        .class(cls)
        .attr("aria-label", label)
        .title(title)
        .child(icon(ic, sz))
}

pub fn view(a: &mut App) -> VNode {
    let Some(v) = a.lightbox.as_ref() else {
        return VNode::Empty;
    };
    let Some(item) = v.items.get(v.pos).cloned() else {
        return VNode::Empty;
    };
    let total = v.items.len();
    let pos = v.pos;
    let has_prev = pos > 0;
    let has_next = pos + 1 < total;
    let carry = v.carry;
    let is_review = item.review.is_some();
    let title = if item.name.is_empty() {
        "Image".to_string()
    } else {
        item.name.clone()
    };

    let stage: VNode = if item.is_video {
        let rev = item.review.clone();
        let gen_id = Cell::new(0u32);
        let gen_rc = std::rc::Rc::new(gen_id);
        let g1 = gen_rc.clone();
        h("div")
            .key(format!("vid:{pos}:{}", item.src))
            .class("lb-stage is-video")
            .click(|e| {
                if e.target() == e.current_target() {
                    close();
                }
            })
            .child(
                h("video")
                    .class("lb-video")
                    .attr("src", item.src.clone())
                    .attr("controls", "")
                    .attr("playsinline", "")
                    .attr("preload", "auto")
                    .attr("aria-label", title.clone())
                    .mounted(move |el| {
                        g1.set(next_stage_gen());
                        mount_video(el, rev.clone(), carry);
                    })
                    .unmounted(move || unmount_stage(gen_rc.get())),
            )
            .into()
    } else {
        let can_nav = total > 1;
        let gen_rc = std::rc::Rc::new(Cell::new(0u32));
        let g1 = gen_rc.clone();
        h("div")
            .key(format!("img:{pos}:{}", item.src))
            .class("lb-stage is-image")
            .mounted(move |el| {
                g1.set(next_stage_gen());
                mount_image(el, can_nav, has_prev, has_next);
            })
            .unmounted(move || unmount_stage(gen_rc.get()))
            .child(
                h("img")
                    .class("lb-img")
                    .attr("src", item.src.clone())
                    .attr("alt", item.name.clone())
                    .attr("draggable", "false"),
            )
            .into()
    };

    let mut meta = h("div").class("lb-meta");
    if !item.name.is_empty() {
        meta = meta.child(h("span").class("lb-name").txt(item.name.clone()));
    }
    if total > 1 {
        meta = meta.child(
            h("span")
                .class("lb-count mono")
                .txt(format!("{} / {total}", pos + 1)),
        );
    }

    let mut actions = h("div").class("lb-actions");
    if !item.is_video {
        actions = actions.child(
            h("div")
                .class("lb-zoom-tools")
                .child(
                    icon_btn("iconbtn lb-zoom-out", "Zoom out", "Zoom out (-)", "minus", 16)
                        .on_quiet("click", |_| zoom_by(1.0 / 1.35)),
                )
                .child(
                    h("button")
                        .typ("button")
                        .id("perch-lb-zoom")
                        .class("btn sm mono lb-zoom-pct")
                        .title("Fit / 100% (0 to reset)")
                        .on_quiet("click", |_| zoom_pill_click())
                        .keep(),
                )
                .child(
                    icon_btn("iconbtn lb-zoom-in", "Zoom in", "Zoom in (+)", "plus", 16)
                        .on_quiet("click", |_| zoom_by(1.35)),
                ),
        );
        if !is_review {
            actions = actions.child(
                h("a")
                    .class("btn sm")
                    .href(item.src.clone())
                    .attr("target", "_blank")
                    .attr("rel", "noopener")
                    .on_quiet("click", |e| e.stop_propagation())
                    .txt("Open in new tab"),
            );
        }
    } else {
        if is_review {
            actions = actions.child(
                h("button")
                    .typ("button")
                    .class("btn sm lb-ts")
                    .attr("aria-label", "Comment at current time")
                    .title("Comment at current video timestamp")
                    .click(|_| comment_at_timestamp())
                    .child(icon("chat", 15))
                    .child(
                        h("span")
                            .id("perch-lb-ts-label")
                            .class("mono")
                            .keep(),
                    ),
            );
        }
        actions = actions.child(
            icon_btn(
                "iconbtn lb-native-fs",
                "Toggle browser full screen",
                "Browser full screen",
                "fit",
                18,
            )
            .on_quiet("click", |_| toggle_native_fs()),
        );
    }
    actions = actions.child(
        icon_btn("iconbtn lb-close", "Close", "Close (Esc)", "x", 20).click(|e| {
            e.stop_propagation();
            close();
        }),
    );

    let mut root = h("div")
        .id("perch-lightbox")
        .class("lightbox")
        .attr("role", "dialog")
        .attr("aria-modal", "true")
        .attr("aria-label", title)
        .attr("data-kind", if item.is_video { "video" } else { "image" })
        .attr("data-index", pos.to_string())
        .attr("data-count", total.to_string())
        .child(h("div").class("lb-top").child(meta).child(actions))
        .child(stage);

    if total > 1 {
        root = root
            .child(
                icon_btn("lb-arrow lb-prev", "Previous file", "Previous (←)", "back", 22)
                    .disabled(!has_prev)
                    .click(|e| {
                        e.stop_propagation();
                        step(-1);
                    }),
            )
            .child(
                icon_btn("lb-arrow lb-next", "Next file", "Next (→)", "right", 22)
                    .disabled(!has_next)
                    .click(|e| {
                        e.stop_propagation();
                        step(1);
                    }),
            );
    }

    root.into()
}

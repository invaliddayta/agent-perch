//! Browser helpers: window/document, storage, time, JSON API calls, clipboard, timers.

use crate::json::Value;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Document, Element, HtmlElement, Request, RequestInit, Response, Storage, Window};

pub fn win() -> Window {
    web_sys::window().expect("window")
}
pub fn doc() -> Document {
    win().document().expect("document")
}
pub fn local() -> Option<Storage> {
    win().local_storage().ok().flatten()
}
pub fn session() -> Option<Storage> {
    win().session_storage().ok().flatten()
}
pub fn ls_get(k: &str) -> Option<String> {
    local()?.get_item(k).ok().flatten()
}
pub fn ls_set(k: &str, v: &str) {
    if let Some(s) = local() {
        let _ = s.set_item(k, v);
    }
}
pub fn ss_get(k: &str) -> Option<String> {
    session()?.get_item(k).ok().flatten()
}
pub fn ss_set(k: &str, v: &str) {
    if let Some(s) = session() {
        let _ = s.set_item(k, v);
    }
}

pub fn date_now() -> f64 {
    js_sys::Date::now()
}

/// Local "HH:MM" (like `toLocaleTimeString([], {hour: "2-digit", minute: "2-digit", hour12: false})`).
pub fn clock(ts: f64) -> String {
    let off = -js_sys::Date::new(&JsValue::from_f64(ts)).get_timezone_offset();
    crate::fmt::hhmm(ts, off)
}

pub fn alert(msg: &str) {
    let _ = win().alert_with_message(msg);
}

pub fn hidden() -> bool {
    doc().hidden()
}

pub fn media(q: &str) -> bool {
    win()
        .match_media(q)
        .ok()
        .flatten()
        .is_some_and(|m| m.matches())
}

pub fn by_id(id: &str) -> Option<Element> {
    doc().get_element_by_id(id)
}

pub fn target_value(e: &web_sys::Event) -> String {
    let Some(t) = e.current_target().or_else(|| e.target()) else {
        return String::new();
    };
    if let Some(i) = t.dyn_ref::<web_sys::HtmlInputElement>() {
        i.value()
    } else if let Some(t) = t.dyn_ref::<web_sys::HtmlTextAreaElement>() {
        t.value()
    } else if let Some(s) = t.dyn_ref::<web_sys::HtmlSelectElement>() {
        s.value()
    } else {
        String::new()
    }
}

/// `window.perchApp`, the Android app's bridge, if this page runs inside it.
pub fn perch_app() -> Option<js_sys::Object> {
    let v = js_sys::Reflect::get(&win(), &"perchApp".into()).ok()?;
    if v.is_undefined() || v.is_null() {
        None
    } else {
        v.dyn_into().ok()
    }
}
/// Calls `perchApp.<method>(args…)`; None when there is no such method.
pub fn app_call(method: &str, args: &[JsValue]) -> Option<JsValue> {
    let app = perch_app()?;
    let f = js_sys::Reflect::get(&app, &method.into())
        .ok()?
        .dyn_into::<js_sys::Function>()
        .ok()?;
    let arr: js_sys::Array = args.iter().collect();
    f.apply(&app, &arr).ok()
}
pub fn app_has(method: &str) -> bool {
    perch_app()
        .and_then(|a| js_sys::Reflect::get(&a, &method.into()).ok())
        .is_some_and(|f| f.is_function())
}

pub fn secure_context() -> bool {
    win().is_secure_context()
}

/// setTimeout with a Rust closure (fires once).
pub fn timeout(ms: i32, f: impl FnOnce() + 'static) -> i32 {
    let c = Closure::once_into_js(f);
    win()
        .set_timeout_with_callback_and_timeout_and_arguments_0(c.unchecked_ref(), ms)
        .unwrap_or(0)
}
pub fn clear_timeout(id: i32) {
    win().clear_timeout_with_handle(id);
}

pub fn err_text(e: &JsValue) -> String {
    if let Some(e) = e.dyn_ref::<js_sys::Error>() {
        return String::from(e.message());
    }
    e.as_string().unwrap_or_else(|| format!("{e:?}"))
}

/// The small JSON API (`store.ts` `api`): never fails; errors come back as `{"error": …}`.
pub async fn api(path: &str, data: Option<Value>) -> Value {
    match api_inner(path, data).await {
        Ok(v) => v,
        Err(e) => crate::json::json!({ "error": format!("offline: {e}") }),
    }
}

async fn api_inner(path: &str, data: Option<Value>) -> Result<Value, String> {
    let init = RequestInit::new();
    init.set_method(if data.is_some() { "POST" } else { "GET" });
    let headers = web_sys::Headers::new().map_err(|e| err_text(&e))?;
    let _ = headers.set("content-type", "application/json");
    init.set_headers(&headers);
    if let Some(d) = &data {
        init.set_body(&JsValue::from_str(&d.to_string()));
    }
    let req = Request::new_with_str_and_init(path, &init).map_err(|e| err_text(&e))?;
    let r: Response = JsFuture::from(win().fetch_with_request(&req))
        .await
        .map_err(|e| err_text(&e))?
        .unchecked_into();
    let status = r.status();
    let text = JsFuture::from(r.text().map_err(|e| err_text(&e))?)
        .await
        .map_err(|e| err_text(&e))?
        .as_string()
        .unwrap_or_default();
    Ok(crate::json::parse(&text).unwrap_or_else(|_| crate::json::json!({ "error": if text.is_empty() { format!("HTTP {status}") } else { text } })))
}

pub fn error_of(v: &Value) -> Option<String> {
    v.get("error")
        .and_then(|e| e.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Clipboard copy that also works without HTTPS (hidden textarea + execCommand).
pub async fn copy_text(text: String) -> bool {
    if secure_context() {
        let cb = win().navigator().clipboard();
        if JsFuture::from(cb.write_text(&text)).await.is_ok() {
            return true;
        }
    }
    let d = doc();
    let Ok(ta) = d.create_element("textarea") else {
        return false;
    };
    let ta: web_sys::HtmlTextAreaElement = ta.unchecked_into();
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

pub fn focus(el: &Element) {
    if let Some(h) = el.dyn_ref::<HtmlElement>() {
        let _ = h.focus();
    }
}

pub fn console_warn(msg: &str) {
    web_sys::console::warn_1(&JsValue::from_str(msg));
}

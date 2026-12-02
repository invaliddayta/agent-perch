//! The Settings route. The view itself is the lazily loaded `perch-settings` wasm
//! (`window.perchSettings`): once it is in, a host element is mounted here, handed to it, and
//! given each new state snapshot.

use super::app::App;
use super::dom::{VNode, h};
use super::lazy;
use std::rc::Rc;
use wasm_bindgen::JsValue;

const MODULE: &str = "perchSettings";

fn call(f: &str, args: &[&JsValue]) {
    if let Some(Ok(m)) = lazy::module(MODULE) {
        lazy::call(&m, f, args);
    }
}

pub fn view(a: &App) -> VNode {
    let raw: Rc<str> = a.snap_val.as_ref().map(|v| v.to_string()).unwrap_or_default().into();
    match lazy::module(MODULE) {
        Some(Ok(_)) => {
            let r2 = raw.clone();
            h("div")
                .class("lazy-host")
                .key("settings")
                .keep()
                .mounted(move |el| call("mount", &[el, &JsValue::from_str(&r2)]))
                .after(move |_| call("update", &[&JsValue::from_str(&raw)]))
                .unmounted(|| call("unmount", &[]))
                .into()
        }
        r => h("div")
            .class("view settings")
            .child(h("header").class("vh").child(h("h1").txt("Settings")))
            .child(h("div").class("pad faint").txt(if r.is_some() {
                "Could not load Settings."
            } else {
                "loading models from pi…"
            }))
            .into(),
    }
}

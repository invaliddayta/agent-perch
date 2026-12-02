//! Lazily loaded wasm modules: `window.perchX()` (set by the boot loader, scripts/build-web.sh)
//! imports and initialises one once and resolves to its exports.

use super::dom::request_render;
use super::util::win;
use std::cell::RefCell;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};

enum Module {
    Loading,
    Ready(JsValue),
    Failed,
}

thread_local! {
    static MODULES: RefCell<Vec<(&'static str, Module)>> = const { RefCell::new(Vec::new()) };
}

/// The module behind `window[global]()`: `Some(Ok(exports))` once loaded, `Some(Err(()))` if
/// loading failed, `None` while it loads (starts loading on the first call and re-renders the
/// page when done).
pub fn module(global: &'static str) -> Option<Result<JsValue, ()>> {
    let known = MODULES.with(|m| {
        m.borrow()
            .iter()
            .find(|(g, _)| *g == global)
            .map(|(_, v)| match v {
                Module::Loading => None,
                Module::Ready(v) => Some(Ok(v.clone())),
                Module::Failed => Some(Err(())),
            })
    });
    if let Some(k) = known {
        return k;
    }
    MODULES.with(|m| m.borrow_mut().push((global, Module::Loading)));
    spawn_local(async move {
        let r: Result<JsValue, JsValue> = async {
            let f: js_sys::Function = js_sys::Reflect::get(&win(), &global.into())?.dyn_into()?;
            let p: js_sys::Promise = f.call0(&JsValue::NULL)?.dyn_into()?;
            JsFuture::from(p).await
        }
        .await;
        MODULES.with(|m| {
            for (g, v) in m.borrow_mut().iter_mut() {
                if *g == global {
                    *v = r.clone().map_or(Module::Failed, Module::Ready);
                }
            }
        });
        request_render();
    });
    None
}

/// Call the exported function `name` of a loaded module.
pub fn call(m: &JsValue, name: &str, args: &[&JsValue]) -> Option<JsValue> {
    let f: js_sys::Function = js_sys::Reflect::get(m, &name.into())
        .ok()?
        .dyn_into()
        .ok()?;
    let a = js_sys::Array::new();
    for x in args {
        a.push(x);
    }
    f.apply(m, &a).ok()
}

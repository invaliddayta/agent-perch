//! What another app shared with perch through Android's share sheet. The app keeps copies and
//! says so (`window.perchShared()`, or it is already waiting when the page starts); the page
//! takes them once (`perchApp.shared()`): text goes into the boss chat's composer, files become
//! attachments there like picked ones. Only a sentence and Send are left to do.

use super::app::with;
use super::attach;
use super::dom::request_render;
use super::util::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Blob, File, Response};

pub fn install_bridge() {
    let f = Closure::<dyn FnMut()>::new(take);
    let _ = js_sys::Reflect::set(&win(), &"perchShared".into(), &f.into_js_value());
    take();
}

/// One shared file, fetched from the address the app answers itself.
async fn fetch_file(url: &str, name: &str, typ: &str) -> Result<File, String> {
    let r: Response = JsFuture::from(win().fetch_with_str(url)).await.map_err(|e| err_text(&e))?.unchecked_into();
    if !r.ok() {
        return Err(format!("HTTP {}", r.status()));
    }
    let blob: Blob = JsFuture::from(r.blob().map_err(|e| err_text(&e))?).await.map_err(|e| err_text(&e))?.unchecked_into();
    let bag = web_sys::FilePropertyBag::new();
    bag.set_type(typ);
    File::new_with_blob_sequence_and_options(&js_sys::Array::of1(&blob), name, &bag).map_err(|e| err_text(&e))
}

fn take() {
    let Some(v) = app_call("shared", &[]).and_then(|v| v.as_string()).and_then(|s| crate::json::parse(&s).ok()) else {
        return;
    };
    let str_of = |v: &crate::json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    let text = str_of(&v, "text");
    let files: Vec<(String, String, String)> = v
        .get("files")
        .and_then(|f| f.as_array())
        .map(|a| a.iter().map(|f| (str_of(f, "url"), str_of(f, "name"), str_of(f, "type"))).collect())
        .unwrap_or_default();
    if text.is_empty() && files.is_empty() {
        return;
    }
    let (att, draft) = with(|a| a.chat.composer());
    if !text.is_empty() {
        let cur = draft.state().text;
        draft.edit(if cur.trim().is_empty() { text } else { format!("{}\n{text}", cur.trim_end()) });
    }
    let _ = win().location().set_hash("#/boss");
    att.borrow_mut().reading += files.len();
    request_render();
    spawn_local(async move {
        for (url, name, typ) in files {
            let r = fetch_file(&url, &name, &typ).await;
            att.borrow_mut().reading -= 1;
            match r {
                Ok(f) => attach::composer_add(&att, &draft, vec![f]),
                Err(e) => att.borrow_mut().err = format!("{}: {e}", if name.is_empty() { "shared file" } else { &name }),
            }
            request_render();
        }
    });
}

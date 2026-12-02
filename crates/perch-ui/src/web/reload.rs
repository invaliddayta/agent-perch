//! One reload safety check (`page-reload.ts`) for version changes, visibility changes and
//! lazy-chunk recovery, plus the stale-version retry of `store.ts`.

use super::app::with;
use super::dom::request_render;
use super::util::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use wasm_bindgen::JsCast;

pub const FINISH_WORK: &str = "Finish sending, uploading or dictating before reloading.";
pub const SAVE_REVIEW: &str =
    "Review draft storage is unavailable. Save or copy your draft before reloading.";

thread_local! {
    static BLOCKERS: RefCell<BTreeMap<String, Rc<dyn Fn() -> String>>> = RefCell::new(BTreeMap::new());
}

pub fn track_review_draft(key: &str, block: Rc<dyn Fn() -> String>) {
    BLOCKERS.with(|b| b.borrow_mut().insert(key.to_string(), block));
}
pub fn untrack_review_draft(key: &str) {
    BLOCKERS.with(|b| b.borrow_mut().remove(key));
}

/// Reloads unless something would be lost; returns why not ("" when it reloaded or deferred).
pub fn reload_page(defer_visible_draft: bool) -> String {
    let d = doc();
    if d.query_selector(".pending > *, .micbtn.starting, .micbtn.recording, .micbtn.finishing, form textarea[readonly], form input[readonly]").ok().flatten().is_some() {
        return FINISH_WORK.into();
    }
    // Consult live draft state even when a review file is collapsed and has no textarea.
    let blockers: Vec<_> = BLOCKERS.with(|b| b.borrow().values().cloned().collect());
    for block in blockers {
        let reason = block();
        if !reason.is_empty() {
            return reason;
        }
    }
    let tracked = |id: &str| BLOCKERS.with(|b| b.borrow().contains_key(id));
    let mut visible_draft = false;
    if let Ok(fields) = d.query_selector_all("textarea, input:not([type]), input[type=text]") {
        for i in 0..fields.length() {
            let Some(n) = fields.item(i) else { continue };
            let (value, id) = if let Some(t) = n.dyn_ref::<web_sys::HtmlTextAreaElement>() {
                (t.value(), t.id())
            } else if let Some(t) = n.dyn_ref::<web_sys::HtmlInputElement>() {
                (t.value(), t.id())
            } else {
                continue;
            };
            if value.trim().is_empty() {
                continue;
            }
            if !tracked(&id) {
                return "Finish or copy other unsent text before reloading.".into();
            }
            visible_draft = true;
        }
    }
    // Do not interrupt a user editing a visible (even safely persisted) review on an SSE tick.
    if !defer_visible_draft || !visible_draft {
        let _ = win().location().reload();
    }
    String::new()
}

/// A phone can keep the old document open for days. Never bypass the shared guard, even for a
/// hidden document or a later visibility-triggered retry.
pub fn retry_stale_reload() {
    if !with(|a| a.stale) {
        return;
    }
    let reason = reload_page(false);
    if with(|a| std::mem::replace(&mut a.reload_notice, reason.clone()) != reason) {
        request_render();
    }
}

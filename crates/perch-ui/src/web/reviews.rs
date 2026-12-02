//! "Needs review" on the overview (`reviews.tsx`): media and 3D files an agent wants the user to
//! look at, with a comment composer per file and "Mark reviewed". The 3D viewer is the separate
//! `perch-viewer` wasm, loaded only when a model file is opened (`window.perchViewer()`, set by
//! the boot loader).

use super::app::{App, Instances, S, with};
use super::dom::{VNode, h, request_render, when};
use super::media_viewer;
use super::reload::{
    FINISH_WORK, SAVE_REVIEW, reload_page, track_review_draft, untrack_review_draft,
};
use super::ui::icon;
use super::util::*;
use super::voice::{new_draft, voice_button, voice_status};
use crate::types::{Review, ReviewFile, Snapshot};
use crate::voice_draft::{Phase, VoiceDraft, can_send};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};

enum Viewer {
    Idle,
    Loading,
    Ready(JsValue),
    Failed,
}

thread_local! {
    static VIEWER: RefCell<Viewer> = const { RefCell::new(Viewer::Idle) };
}

fn ensure_viewer() {
    let start = VIEWER.with(|v| {
        let mut v = v.borrow_mut();
        if matches!(*v, Viewer::Idle) {
            *v = Viewer::Loading;
            true
        } else {
            false
        }
    });
    if !start {
        return;
    }
    spawn_local(async {
        let r: Result<JsValue, JsValue> = async {
            let f: js_sys::Function =
                js_sys::Reflect::get(&win(), &"perchViewer".into())?.dyn_into()?;
            let p: js_sys::Promise = f.call0(&JsValue::NULL)?.dyn_into()?;
            JsFuture::from(p).await
        }
        .await;
        VIEWER.with(|v| {
            *v.borrow_mut() = if let Ok(m) = r {
                Viewer::Ready(m)
            } else {
                Viewer::Failed
            }
        });
        request_render();
    });
}

pub struct FileState {
    key: String,
    draft: VoiceDraft,
    open: bool,
    error: bool,
    send_error: String,
    marking: bool,
    reload_err: String,
    mark_guard: Rc<Cell<bool>>,
    reviewed: Rc<Cell<bool>>,
    composing: Rc<Cell<bool>>,
    saved: (String, Vec<String>),
    viewer: Rc<RefCell<Option<JsValue>>>,
}

#[derive(Default)]
pub struct State {
    files: Instances<FileState>,
}

impl State {
    pub fn sweep(&mut self) {
        self.files.sweep(|f| {
            let f = f.borrow();
            untrack_review_draft(&f.key);
            f.draft.dispose();
        });
    }
}

/// The draft (text, take ids) kept in sessionStorage under `key`.
fn load_draft(key: &str) -> Option<(String, Vec<String>)> {
    let v = crate::json::parse(&ss_get(key)?).ok()?;
    let text = v.get("text")?.as_str()?.to_string();
    let ids = v.get("takeIds")?.as_array()?;
    Some((
        text,
        ids.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
    ))
}

fn store_draft(key: &str, text: &str, take_ids: &[String]) {
    if text.trim().is_empty() {
        if let Some(s) = session() {
            let _ = s.remove_item(key);
        }
    } else {
        ss_set(
            key,
            &crate::json::json!({ "text": text, "takeIds": take_ids }).to_string(),
        );
    }
}

fn new_file(id: &str, index: usize) -> FileState {
    let key = format!("perch-review-draft:{id}:{index}");
    let (text, ids) = load_draft(&key).unwrap_or_default();
    let draft = new_draft(text.clone(), ids.clone());
    let st = FileState {
        key: key.clone(),
        draft: draft.clone(),
        open: false,
        error: false,
        send_error: String::new(),
        marking: false,
        reload_err: String::new(),
        mark_guard: Rc::new(Cell::new(false)),
        reviewed: Rc::new(Cell::new(false)),
        composing: Rc::new(Cell::new(false)),
        saved: (text, ids),
        viewer: Rc::new(RefCell::new(None)),
    };
    let (reviewed, guard, composing, k2) = (
        st.reviewed.clone(),
        st.mark_guard.clone(),
        st.composing.clone(),
        key.clone(),
    );
    track_review_draft(
        &key,
        Rc::new(move || {
            if reviewed.get() {
                return String::new();
            }
            let s = draft.state();
            if s.busy
                || guard.get()
                || composing.get()
                || matches!(
                    s.voice.phase,
                    Phase::Starting | Phase::Recording | Phase::Finishing
                )
            {
                return FINISH_WORK.into();
            }
            if let Some(f) =
                by_id(&k2).and_then(|e| e.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
                && f.value() != s.text
            {
                return SAVE_REVIEW.into();
            }
            if !s.text.trim().is_empty()
                && load_draft(&k2) != Some((s.text.clone(), s.take_ids.clone()))
            {
                return SAVE_REVIEW.into();
            }
            String::new()
        }),
    );
    st
}

fn send(st: &S<FileState>, id: &str, index: usize) {
    let (draft, reviewed, guard, key) = {
        let f = st.borrow();
        (
            f.draft.clone(),
            f.reviewed.clone(),
            f.mark_guard.clone(),
            f.key.clone(),
        )
    };
    if reviewed.get() || guard.get() || !can_send(&draft.state(), false) {
        return;
    }
    st.borrow_mut().send_error.clear();
    let (st, id) = (st.clone(), id.to_string());
    spawn_local(async move {
        let r = draft
            .send(
                Box::new(move |text, take_ids| {
                    Box::pin(async move {
                        let r = api("/api/reviews/comment", Some(crate::json::json!({ "id": id, "index": index, "text": text, "takeIds": take_ids }))).await;
                        if r.get("ok").and_then(|o| o.as_bool()) != Some(true) {
                            return Err(error_of(&r).unwrap_or_else(|| "Could not queue this comment. Please try again.".into()));
                        }
                        // Still clear the submitted draft if the user navigated away mid-send.
                        reviewed.set(true);
                        store_draft(&key, "", &[]);
                        Ok(())
                    })
                }),
                false,
            )
            .await;
        if let Err(e) = r {
            st.borrow_mut().send_error = e;
        }
        request_render();
    });
}

fn mark(st: &S<FileState>, id: &str, index: usize) {
    let (draft, reviewed, guard, key) = {
        let f = st.borrow();
        (
            f.draft.clone(),
            f.reviewed.clone(),
            f.mark_guard.clone(),
            f.key.clone(),
        )
    };
    if reviewed.get() || guard.get() || draft.state().busy {
        return;
    }
    guard.set(true);
    {
        let mut f = st.borrow_mut();
        f.marking = true;
        f.send_error.clear();
    }
    draft.cancel();
    let (st, id) = (st.clone(), id.to_string());
    spawn_local(async move {
        let r = api(
            "/api/reviews/reviewed",
            Some(crate::json::json!({ "id": id, "index": index })),
        )
        .await;
        if r.get("ok").and_then(|o| o.as_bool()) == Some(true) {
            reviewed.set(true);
            store_draft(&key, "", &[]);
        } else {
            let mut f = st.borrow_mut();
            f.send_error = error_of(&r).unwrap_or_else(|| "Could not mark reviewed.".into());
            guard.set(false);
            f.marking = false;
        }
        request_render();
    });
}

fn model_viewer(st: &S<FileState>, src: String, name: &str, size: f64) -> VNode {
    ensure_viewer();
    let module = VIEWER.with(|v| match &*v.borrow() {
        Viewer::Ready(m) => Some(Ok(m.clone())),
        Viewer::Failed => Some(Err(())),
        _ => None,
    });
    match module {
        None => h("p")
            .class("small model-loading")
            .attr("role", "status")
            .txt("Loading 3D viewer…")
            .into(),
        Some(Err(())) => {
            let reload_err = st.borrow().reload_err.clone();
            let st = st.clone();
            h("div")
                .class("err")
                .attr("role", "status")
                .txt("Could not load the 3D viewer. Perch may have been updated. ")
                .child(
                    h("button")
                        .class("link")
                        .typ("button")
                        .click(move |_| st.borrow_mut().reload_err = reload_page(false))
                        .txt("Reload and keep review drafts"),
                )
                .child(when(!reload_err.is_empty(), || {
                    h("p").txt(reload_err.clone()).into()
                }))
                .into()
        }
        Some(Ok(m)) => {
            let (h1, h2) = (st.borrow().viewer.clone(), st.borrow().viewer.clone());
            let name = name.to_string();
            h("div")
                .class("model-host")
                .attr("data-size", crate::fmt::num(size))
                .keep()
                .mounted(move |el| {
                    let r: Result<JsValue, JsValue> = (|| {
                        let f: js_sys::Function =
                            js_sys::Reflect::get(&m, &"mount_model_viewer".into())?.dyn_into()?;
                        f.call3(
                            &JsValue::NULL,
                            el,
                            &JsValue::from_str(&src),
                            &JsValue::from_str(&name),
                        )
                    })();
                    match r {
                        Ok(handle) => *h1.borrow_mut() = Some(handle),
                        Err(e) => console_warn(&format!("3D viewer: {}", err_text(&e))),
                    }
                })
                .unmounted(move || {
                    if let Some(handle) = h2.borrow_mut().take()
                        && let Ok(d) = js_sys::Reflect::get(&handle, &"dispose".into())
                            .and_then(|d| d.dyn_into::<js_sys::Function>())
                    {
                        let _ = d.call0(&handle);
                    }
                })
                .into()
        }
    }
}

pub fn video_dom_id(id: &str, index: usize) -> String {
    format!("rv-{id}-{index}")
}

fn details_dom_id(id: &str, index: usize) -> String {
    format!("rd-{id}-{index}")
}

/// Insert a `[M:SS] ` timestamp into the review file's comment draft, open its `<details>`,
/// and focus the comment textarea so the user can keep typing/dictating.
pub fn insert_timestamp(id: &str, index: usize, secs: f64) {
    let key = with(|a| {
        let st = a
            .reviews
            .files
            .get(&format!("{id}:{index}"), || new_file(id, index));
        let mut fs = st.borrow_mut();
        fs.open = true;
        let next = crate::media_zoom::append_timestamp(&fs.draft.state().text, secs);
        let ids = fs.draft.state().take_ids;
        fs.draft.edit(next.clone());
        fs.saved = (next.clone(), ids.clone());
        store_draft(&fs.key, &next, &ids);
        fs.key.clone()
    });
    if let Some(d) = by_id(&details_dom_id(id, index))
        .and_then(|e| e.dyn_into::<web_sys::HtmlDetailsElement>().ok())
    {
        d.set_open(true);
    }
    request_render();
    timeout(30, move || {
        if let Some(el) = by_id(&key).and_then(|e| e.dyn_into::<web_sys::HtmlTextAreaElement>().ok()) {
            el.scroll_into_view();
            let _ = el.focus();
            let len = el.value().encode_utf16().count() as u32;
            let _ = el.set_selection_range(len, len);
        }
    });
}

fn file(a: &mut App, id: &str, index: usize, f: &ReviewFile) -> VNode {
    let st = a
        .reviews
        .files
        .get(&format!("{id}:{index}"), || new_file(id, index));
    let (draft, key, open, error, send_error, marking, composing) = {
        let mut fs = st.borrow_mut();
        let s = fs.draft.state();
        if fs.saved.0 != s.text || fs.saved.1 != s.take_ids {
            fs.saved = (s.text.clone(), s.take_ids.clone());
            store_draft(&fs.key, &s.text, &s.take_ids);
        }
        (
            fs.draft.clone(),
            fs.key.clone(),
            fs.open,
            fs.error,
            fs.send_error.clone(),
            fs.marking,
            fs.composing.clone(),
        )
    };
    let state = draft.state();
    let busy = state.busy;
    let src = format!("/api/reviews/{id}/{index}");
    let failed = {
        let st = st.clone();
        move |_: &web_sys::Event| st.borrow_mut().error = true
    };
    let verb = match f.kind.as_str() {
        "video" => "Watch",
        "audio" => "Listen",
        "model" => "Inspect 3D",
        _ => "View",
    };
    let (id_vid, id_img, id_img_btn) = (id.to_string(), id.to_string(), id.to_string());
    let media: VNode = when(open && !error, || match f.kind.as_str() {
        "video" => h("div")
            .class("review-media review-media-video")
            .child(
                h("video")
                    .id(video_dom_id(id, index))
                    .attr("src", src.clone())
                    .attr("controls", "")
                    .attr("playsinline", "")
                    .attr("preload", "none")
                    .attr("aria-label", f.name.clone())
                    .on("error", failed.clone()),
            )
            .child(
                h("div")
                    .class("review-media-bar")
                    .child(
                        h("button")
                            .typ("button")
                            .class("btn sm review-fs-btn review-video-fs")
                            .attr("aria-label", format!("Watch {} full screen", f.name))
                            .click(move |_| media_viewer::open_review(&id_vid, index, true))
                            .child(icon("fit", 15))
                            .txt(" Full screen"),
                    ),
            )
            .into(),
        "audio" => h("audio")
            .attr("src", src.clone())
            .attr("controls", "")
            .attr("preload", "none")
            .attr("aria-label", f.name.clone())
            .on("error", failed.clone())
            .into(),
        "model" => model_viewer(&st, src.clone(), &f.name, f.size),
        _ => h("div")
            .class("review-media review-media-img")
            .child(
                h("img")
                    .class("review-img")
                    .attr("src", src.clone())
                    .attr("alt", f.name.clone())
                    .on("error", failed.clone())
                    .click(move |_| media_viewer::open_review(&id_img, index, false)),
            )
            .child(
                h("button")
                    .typ("button")
                    .class("btn sm review-fs-btn review-img-fs")
                    .attr("aria-label", format!("Open {} full screen", f.name))
                    .title("Full screen")
                    .click(move |_| media_viewer::open_review(&id_img_btn, index, false))
                    .child(icon("fit", 15)),
            )
            .into(),
    });
    let (st_t, st_s, st_s2, st_m) = (st.clone(), st.clone(), st.clone(), st.clone());
    let (id1, id2, id3) = (id.to_string(), id.to_string(), id.to_string());
    let (c1, c2, c3) = (composing.clone(), composing.clone(), composing);
    let d1 = draft.clone();
    h("details")
        .key(index.to_string())
        .id(details_dom_id(id, index))
        .class("review-file")
        .on("toggle", move |e| {
            let is_open = e
                .current_target()
                .and_then(|t| js_sys::Reflect::get(&t, &"open".into()).ok())
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut f = st_t.borrow_mut();
            f.open = is_open;
            f.error = false;
            if !is_open && !f.draft.state().busy {
                f.draft.cancel();
            }
        })
        .child(
            h("summary")
                .child(h("b").txt(verb))
                .txt(format!(" {}", f.name)),
        )
        .child(media)
        .child(when(open && error, || {
            h("p")
                .class("err")
                .attr("role", "status")
                .txt("Could not load this file. Close and reopen it to try again.")
                .into()
        }))
        .child(when(open, || {
            h("form")
                .class("review-comment")
                .on("submit", move |e| {
                    e.prevent_default();
                    send(&st_s, &id1, index);
                })
                .child(
                    h("label")
                        .attr("for", key.clone())
                        .txt(format!("Comment on {}", f.name)),
                )
                .child(
                    h("textarea")
                        .id(key.clone())
                        .class("txt")
                        .attr("rows", "2")
                        .value(state.text.clone())
                        .readonly(busy || marking)
                        .attr("placeholder", "Leave feedback…")
                        .on("input", move |e| d1.edit(target_value(e)))
                        .on_quiet("compositionstart", move |_| c1.set(true))
                        .on_quiet("compositionend", move |_| c2.set(false))
                        .on_quiet("keydown", move |e| {
                            let Some(k) = e.dyn_ref::<web_sys::KeyboardEvent>() else {
                                return;
                            };
                            if k.key() != "Enter"
                                || k.shift_key()
                                || k.is_composing()
                                || c3.get()
                                || k.key_code() == 229
                            {
                                return;
                            }
                            e.prevent_default();
                            if !k.repeat() {
                                send(&st_s2, &id2, index);
                            }
                        }),
                )
                .child(voice_status(&draft, &state, None))
                .child(when(!send_error.is_empty(), || {
                    h("p")
                        .class("err")
                        .attr("role", "status")
                        .txt(send_error.clone())
                        .into()
                }))
                .child(
                    h("div")
                        .class("review-tools")
                        .child(
                            h("button")
                                .class("link review-mark")
                                .typ("button")
                                .click(move |_| mark(&st_m, &id3, index))
                                .disabled(busy || marking)
                                .txt("Mark reviewed"),
                        )
                        .child(when(!marking, || voice_button(&draft, &state, busy)))
                        .child(
                            h("button")
                                .class("btn go")
                                .typ("submit")
                                .disabled(marking || !can_send(&state, false))
                                .txt(if busy { "Sending…" } else { "Send" }),
                        ),
                )
                .into()
        }))
        .into()
}

fn card(a: &mut App, item: &Review) -> VNode {
    let pending: Vec<(usize, &ReviewFile)> = item
        .files
        .iter()
        .enumerate()
        .filter(|(i, _)| !item.reviewed.as_ref().is_some_and(|r| r.contains(i)))
        .collect();
    let n = pending.len();
    let files: Vec<VNode> = pending
        .into_iter()
        .map(|(i, f)| file(a, &item.id, i, f))
        .collect();
    h("article")
        .key(item.id.clone())
        .class("review-card")
        .attr("aria-labelledby", format!("review-{}", item.id))
        .child(
            h("h4")
                .id(format!("review-{}", item.id))
                .txt(item.title.clone()),
        )
        .child(h("p").class("review-source small").txt(format!(
            "From {} · {n} {}",
            item.source,
            if n == 1 { "file" } else { "files" }
        )))
        .child(h("p").txt(item.request.clone()))
        .child(h("div").class("review-files").kids(files))
        .into()
}

pub fn view(a: &mut App, s: &Snapshot) -> VNode {
    let Some(items) = s.reviews.as_ref().filter(|r| !r.is_empty()) else {
        return VNode::Empty;
    };
    h("section")
        .class("reviews")
        .attr("aria-labelledby", "reviews-title")
        .child(h("h3").class("sh").id("reviews-title").txt("Needs review"))
        .kids(items.iter().map(|i| card(a, i)).collect::<Vec<_>>())
        .into()
}

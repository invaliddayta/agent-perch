//! Attachments for a message to the boss (`attach.tsx`, `images.tsx`): images go to the model
//! (downscaled in a canvas first), any other file is uploaded to perch's `files/`. Also the
//! chat thumbnails, file links and the full-size image viewer.

use super::app::{S, s};
use super::dom::{VNode, h, request_render, when};
use super::media_viewer;
use super::ui::icon;
use super::util::*;
use crate::fmt::human_size;
use crate::logic::encode_uri_component;
use crate::signal::Signal;
use crate::types::ChatFile;
use crate::voice_draft::{VoiceDraft, can_send};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Blob, File, HtmlCanvasElement, ImageBitmap, XmlHttpRequest};

const MAX_IMAGES: usize = 8;
const MAX_FILES: usize = 10;
// Models see about 1.15 megapixels anyway (Anthropic downscales above ~1568 px on the long edge).
const MAX: f64 = 1568.0;
const KEEP_BYTES: f64 = 1_500_000.0;
const OK_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

pub enum Item {
    Image {
        mime: String,
        data: String,
        url: String,
    },
    File {
        file: File,
        name: String,
        size: f64,
        sent: Option<f64>,
    },
}

impl Item {
    fn is_image(&self) -> bool {
        matches!(self, Item::Image { .. })
    }
}

pub struct AttState {
    pub items: Vec<(u32, Item)>,
    pub reading: usize,
    pub err: String,
    pub max: f64,
    next: u32,
}

pub type Att = S<AttState>;

pub fn new_att() -> Att {
    s(AttState {
        items: Vec::new(),
        reading: 0,
        err: String::new(),
        max: (200u64 << 20) as f64,
        next: 0,
    })
}

/// The files of a picker, a drop or a paste (any type).
pub fn files_of_list(list: Option<web_sys::FileList>) -> Vec<File> {
    let Some(l) = list else { return vec![] };
    (0..l.length()).filter_map(|i| l.get(i)).collect()
}
pub fn files_of_items(list: Option<web_sys::DataTransferItemList>) -> Vec<File> {
    let Some(l) = list else { return vec![] };
    (0..l.length())
        .filter_map(|i| l.get(i))
        .filter(|it| it.kind() == "file")
        .filter_map(|it| it.get_as_file().ok().flatten())
        .collect()
}

/// A file's name, or "file" for a nameless one.
fn or_file(name: String) -> String {
    if name.is_empty() { "file".into() } else { name }
}

async fn b64(blob: &Blob) -> Result<String, String> {
    let buf = JsFuture::from(blob.array_buffer())
        .await
        .map_err(|e| err_text(&e))?;
    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
    use base64::Engine;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// A picked, pasted or dropped image, downscaled for the model. Screenshots stay PNG, photos
/// become JPEG.
async fn prepare(file: &File) -> Result<(String, String, String), String> {
    let name = if file.name().is_empty() {
        "this image".to_string()
    } else {
        file.name()
    };
    let typ = file.type_();
    if !typ.starts_with("image/") {
        return Err(format!("{} is not an image", or_file(file.name())));
    }
    let unreadable = || {
        format!(
            "cannot read {name} ({})",
            if typ.is_empty() { "unknown type" } else { &typ }
        )
    };
    let p = win()
        .create_image_bitmap_with_blob(file)
        .map_err(|_| unreadable())?;
    let bmp: ImageBitmap = JsFuture::from(p)
        .await
        .map_err(|_| unreadable())?
        .unchecked_into(); // applies EXIF orientation
    let (bw, bh) = (bmp.width() as f64, bmp.height() as f64);
    let scale = (MAX / bw.max(bh)).min(1.0);
    let mut out: Blob = file.clone().into();
    let mut mime = typ.clone();
    if scale < 1.0
        || !OK_TYPES.contains(&typ.as_str())
        || file.size() > KEEP_BYTES
        || typ == "image/webp"
    {
        let w = (bw * scale).round() as u32;
        let hh = (bh * scale).round() as u32;
        let c: HtmlCanvasElement = doc()
            .create_element("canvas")
            .map_err(|e| err_text(&e))?
            .unchecked_into();
        c.set_width(w);
        c.set_height(hh);
        let ctx: web_sys::CanvasRenderingContext2d = c
            .get_context("2d")
            .ok()
            .flatten()
            .ok_or("no canvas")?
            .unchecked_into();
        let _ = ctx.draw_image_with_image_bitmap_and_dw_and_dh(&bmp, 0.0, 0.0, w as f64, hh as f64);
        let png = typ == "image/png" || typ == "image/gif";
        let mut blob = if png {
            to_blob(&c, "image/png", None).await
        } else {
            None
        };
        if blob.as_ref().is_none_or(|b| b.size() > 3_000_000.0) {
            blob = to_blob(&c, "image/jpeg", Some(0.86)).await;
        }
        let b = blob.ok_or("could not encode the image")?;
        mime = b.type_();
        out = b;
    }
    bmp.close();
    let data = b64(&out).await?;
    let url = web_sys::Url::create_object_url_with_blob(&out).map_err(|e| err_text(&e))?;
    Ok((mime, data, url))
}

async fn to_blob(c: &HtmlCanvasElement, typ: &str, q: Option<f64>) -> Option<Blob> {
    let sig: Signal<Option<Blob>> = Signal::new();
    let s2 = sig.clone();
    let cb = Closure::once_into_js(move |b: JsValue| s2.set(b.dyn_into::<Blob>().ok()));
    let r = match q {
        Some(q) => {
            c.to_blob_with_type_and_encoder_options(cb.unchecked_ref(), typ, &JsValue::from_f64(q))
        }
        None => c.to_blob_with_type(cb.unchecked_ref(), typ),
    };
    if r.is_err() {
        return None;
    }
    sig.await
}

pub fn add(att: &Att, files: Vec<File>) {
    if files.is_empty() {
        return;
    }
    {
        let mut a = att.borrow_mut();
        a.err.clear();
        a.reading += files.len();
    }
    request_render();
    let att = att.clone();
    spawn_local(async move {
        for f in files {
            // Images go to the model as images; one the browser cannot decode (HEIC, SVG) goes
            // as a file.
            let image = if f.type_().starts_with("image/") {
                prepare(&f).await.ok()
            } else {
                None
            };
            let max = att.borrow().max;
            let r = match image {
                Some((mime, data, url)) => Ok(Item::Image { mime, data, url }),
                None if f.size() == 0.0 => Err(format!("{} is empty", or_file(f.name()))),
                None if f.size() > max => Err(format!(
                    "{} is {}; files must be under {}",
                    f.name(),
                    human_size(f.size()),
                    human_size(max)
                )),
                None => Ok(Item::File {
                    file: f.clone(),
                    name: or_file(f.name()),
                    size: f.size(),
                    sent: None,
                }),
            };
            {
                let mut a = att.borrow_mut();
                match r {
                    Ok(it) => {
                        let img = it.is_image();
                        let n = a.items.iter().filter(|(_, x)| x.is_image() == img).count();
                        if n >= if img { MAX_IMAGES } else { MAX_FILES } {
                            a.err = format!(
                                "at most {} per message",
                                if img {
                                    format!("{MAX_IMAGES} images")
                                } else {
                                    format!("{MAX_FILES} files")
                                }
                            );
                        } else {
                            let id = a.next;
                            a.next += 1;
                            a.items.push((id, it));
                        }
                    }
                    Err(e) => a.err = e,
                }
                a.reading -= 1;
            }
            request_render();
        }
    });
}

/// Drops the items `keep` refuses, with their image previews.
fn drop_items(att: &Att, keep: impl Fn(u32) -> bool) {
    att.borrow_mut().items.retain(|(id, it)| {
        if keep(*id) {
            return true;
        }
        if let Item::Image { url, .. } = it {
            let _ = web_sys::Url::revoke_object_url(url);
        }
        false
    });
}

pub fn remove(att: &Att, id: u32) {
    drop_items(att, |x| x != id);
}

pub fn clear(att: &Att) {
    drop_items(att, |_| false);
}

/// One file's upload with progress (fetch has no upload progress).
async fn put(f: &File, progress: impl Fn(f64) + 'static) -> Result<String, String> {
    let name = f.name();
    let x = XmlHttpRequest::new().map_err(|e| err_text(&e))?;
    x.open(
        "POST",
        &format!(
            "/api/upload?name={}",
            encode_uri_component(if name.is_empty() { "file" } else { &name })
        ),
    )
    .map_err(|e| err_text(&e))?;
    let done: Signal<Result<String, String>> = Signal::new();
    if let Ok(up) = x.upload() {
        let p =
            Closure::<dyn FnMut(web_sys::ProgressEvent)>::new(move |e: web_sys::ProgressEvent| {
                if e.length_computable() && e.total() > 0.0 {
                    progress(e.loaded() / e.total());
                }
            });
        up.set_onprogress(Some(&p.into_js_value().unchecked_into()));
    }
    {
        let (d, x2, n) = (done.clone(), x.clone(), name.clone());
        let onload = Closure::<dyn FnMut()>::new(move || {
            let text = x2.response_text().ok().flatten().unwrap_or_default();
            let v: crate::json::Value = crate::json::parse(&text).unwrap_or_default();
            let status = x2.status().unwrap_or(0);
            match v.get("name").and_then(|n| n.as_str()) {
                Some(stored) if status == 200 => d.set(Ok(stored.to_string())),
                _ => d.set(Err(error_of(&v).unwrap_or_else(|| {
                    format!("upload of {n} failed (HTTP {status})")
                }))),
            }
        });
        x.set_onload(Some(&onload.into_js_value().unchecked_into()));
        let (d, n) = (done.clone(), name.clone());
        let onerr = Closure::<dyn FnMut()>::new(move || {
            d.set(Err(format!("upload of {n} failed: offline?")))
        });
        x.set_onerror(Some(&onerr.into_js_value().unchecked_into()));
    }
    x.send_with_opt_blob(Some(f)).map_err(|e| err_text(&e))?;
    done.await
}

/// Upload the files (images go inline with the message).
pub async fn upload(att: &Att) -> Result<(Vec<crate::json::Value>, Vec<String>), String> {
    let mut files = Vec::new();
    let list: Vec<(u32, File)> = att
        .borrow()
        .items
        .iter()
        .filter_map(|(id, it)| {
            if let Item::File { file, .. } = it {
                Some((*id, file.clone()))
            } else {
                None
            }
        })
        .collect();
    for (id, f) in list {
        let set = {
            let att = att.clone();
            move |v: Option<f64>| {
                if let Some((_, Item::File { sent, .. })) =
                    att.borrow_mut().items.iter_mut().find(|(x, _)| *x == id)
                {
                    *sent = v;
                }
                request_render();
            }
        };
        set(Some(0.0));
        let s2 = set.clone();
        let r = put(&f, move |p| s2(Some(p))).await;
        set(None);
        files.push(r?);
    }
    let images = att
        .borrow()
        .items
        .iter()
        .filter_map(|(_, it)| {
            if let Item::Image { mime, data, .. } = it {
                Some(crate::json::json!({ "mimeType": mime, "data": data }))
            } else {
                None
            }
        })
        .collect();
    Ok((images, files))
}

// ------------------------------------------------------------------ message composer (shared)

pub fn ready(att: &Att, draft: &VoiceDraft) -> bool {
    let a = att.borrow();
    a.reading == 0 && can_send(&draft.state(), !a.items.is_empty())
}

pub fn composer_add(att: &Att, draft: &VoiceDraft, files: Vec<File>) {
    if !draft.state().busy {
        add(att, files);
    }
}

/// Both /api/chat composers wait for the final dictation and send the same attachment payload.
pub fn composer_send(
    att: &Att,
    draft: &VoiceDraft,
    worker: Option<String>,
    after: impl FnOnce() + 'static,
) {
    if !ready(att, draft) {
        return;
    }
    att.borrow_mut().err.clear();
    let (att, draft) = (att.clone(), draft.clone());
    let extra = !att.borrow().items.is_empty();
    spawn_local(async move {
        let a2 = att.clone();
        let r = draft
            .send(
                Box::new(move |text, take_ids| {
                    Box::pin(async move {
                        let mut body = match &worker {
                            None => crate::json::json!({ "text": text }),
                            Some(w) => crate::json::json!({
                                "text": format!("About {w}: {}", if text.is_empty() { "(see the attachment)" } else { &text }),
                                "aboutWorker": w,
                            }),
                        };
                        body["takeIds"] = crate::json::json!(take_ids);
                        let (images, files) = upload(&a2).await?;
                        body["images"] = crate::json::json!(images);
                        body["files"] = crate::json::json!(files);
                        let r = api("/api/chat", Some(body)).await;
                        error_of(&r).map_or(Ok(()), Err)
                    })
                }),
                extra,
            )
            .await;
        match r {
            Ok(true) => after(),
            Ok(false) => {}
            Err(e) => att.borrow_mut().err = e,
        }
        request_render();
    });
}

pub fn paste_handler(att: Att, draft: VoiceDraft) -> impl Fn(&web_sys::Event) + 'static {
    move |e| {
        let Some(ce) = e.dyn_ref::<web_sys::ClipboardEvent>() else {
            return;
        };
        let files = files_of_items(ce.clipboard_data().map(|d| d.items()));
        if files.is_empty() {
            return;
        }
        e.prevent_default();
        composer_add(&att, &draft, files);
    }
}

pub fn picker(att: &Att, draft: &VoiceDraft, busy: bool, chat: bool) -> [VNode; 2] {
    let (a1, d1) = (att.clone(), draft.clone());
    [
        h("input")
            .typ("file")
            .attr("multiple", "")
            .attr("hidden", "")
            .on("change", move |e| {
                let Some(el) = e
                    .current_target()
                    .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                else {
                    return;
                };
                composer_add(&a1, &d1, files_of_list(el.files()));
                el.set_value("");
            })
            .into(),
        h("button")
            .typ("button")
            .class("attbtn")
            .attr("aria-label", "Attach files")
            .disabled(busy)
            .title(if chat {
                "Attach images or files (or paste / drop them)"
            } else {
                "Attach images or files"
            })
            .on_quiet("click", |e| {
                // The hidden file input right before this button.
                if let Some(input) = e
                    .current_target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    .and_then(|b| b.previous_element_sibling())
                    && let Some(i) = input.dyn_ref::<web_sys::HtmlElement>()
                {
                    i.click();
                }
            })
            .child(icon("clip", if chat { 19 } else { 18 }))
            .into(),
    ]
}

/// The pending attachments as chips: image previews, files with name and size; each removable.
pub fn chips(att: &Att, busy: bool) -> VNode {
    let a = att.borrow();
    if a.items.is_empty() && a.reading == 0 {
        return VNode::Empty;
    }
    let items: Vec<VNode> = a
        .items
        .iter()
        .map(|(id, it)| {
            let (att, id) = (att.clone(), *id);
            let rm = move |_: &web_sys::Event| remove(&att, id);
            match it {
                Item::Image { url, .. } => h("span")
                    .class("pimg")
                    .child(h("img").attr("src", url.clone()).attr("alt", ""))
                    .child(when(!busy, || {
                        h("button")
                            .typ("button")
                            .attr("aria-label", "Remove image")
                            .click(rm.clone())
                            .child(icon("x", 12))
                            .into()
                    }))
                    .into(),
                Item::File {
                    name, size, sent, ..
                } => h("span")
                    .class("pfile")
                    .title(name.clone())
                    .child(icon("file", 18))
                    .child(
                        h("span")
                            .class("pname")
                            .child(h("span").class("nm").txt(name.clone()))
                            .child(h("span").class("sz mono").txt(match sent {
                                Some(x) => format!("{}%", crate::fmt::num((x * 100.0).round())),
                                None => human_size(*size),
                            })),
                    )
                    .child(when(!busy, || {
                        h("button")
                            .typ("button")
                            .attr("aria-label", format!("Remove {name}"))
                            .click(rm.clone())
                            .child(icon("x", 12))
                            .into()
                    }))
                    .child(match sent {
                        Some(x) => h("span")
                            .class("bar")
                            .style(format!("width: {}%", crate::fmt::num(x * 100.0)))
                            .into(),
                        None => VNode::Empty,
                    })
                    .into(),
            }
        })
        .collect();
    h("div")
        .class("pending")
        .kids(items)
        .child(when(a.reading > 0, || {
            h("span")
                .class("pimg wait")
                .child(h("span").class("spin"))
                .into()
        }))
        .into()
}

/// Files in the chat history: links that download them from the dashboard.
pub fn file_links(files: Option<&Vec<ChatFile>>, expired: &[String], small: bool) -> VNode {
    let Some(files) = files.filter(|f| !f.is_empty()) else {
        return VNode::Empty;
    };
    h("div")
        .class(format!("flinks {}", if small { "small" } else { "" }))
        .kids(files.iter().map(|f| {
            let orig = strip_upload_prefix(&f.name);
            if expired.contains(&f.name) {
                return h("span")
                    .class("flink expired")
                    .title("Deleted by the upload retention")
                    .child(icon("file", if small { 13 } else { 16 }))
                    .child(h("span").class("nm").txt(orig))
                    .child(h("span").class("sz").txt("expired"));
            }
            h("a")
                .class("flink")
                .href(format!("/files/{}", encode_uri_component(&f.name)))
                .attr("download", orig.clone())
                .title(format!("Download {orig}"))
                .child(icon("file", if small { 13 } else { 16 }))
                .child(h("span").class("nm").txt(orig))
                .child(h("span").class("sz mono").txt(human_size(f.size)))
        }))
        .into()
}

/// `f<id>-name` -> `name` (`/^f[a-z0-9]+-/`).
fn strip_upload_prefix(n: &str) -> String {
    if let Some(rest) = n.strip_prefix('f')
        && let Some(i) = rest.find('-')
        && i > 0
        && rest[..i]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return rest[i + 1..].to_string();
    }
    n.to_string()
}

// ------------------------------------------------------------------ viewer

pub fn thumbs(names: Option<&Vec<String>>, expired: &[String], small: bool) -> VNode {
    let Some(names) = names.filter(|n| !n.is_empty()) else {
        return VNode::Empty;
    };
    h("div")
        .class(format!(
            "thumbs {} n{}",
            if small { "small" } else { "" },
            names.len().min(3)
        ))
        .kids(names.iter().map(|n| {
            if expired.contains(n) {
                return h("span")
                    .class("thumb expired")
                    .title("Deleted by the upload retention")
                    .txt("image expired");
            }
            let src = format!("/media/{n}");
            let s2 = src.clone();
            h("button")
                .typ("button")
                .class("thumb")
                .click(move |_| media_viewer::open_image(s2.clone()))
                .attr("aria-label", "View image")
                .child(
                    h("img")
                        .attr("src", src)
                        .attr("alt", "")
                        .attr("loading", "lazy")
                        .attr("decoding", "async"),
                )
        }))
        .into()
}

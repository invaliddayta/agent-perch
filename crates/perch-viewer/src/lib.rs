//! Lazy-loaded WASM WebGL2 PBR 3D GLB viewer for Agent Perch.
//!
//! Exports `mount_model_viewer(container, src, title)` (returning a handle with `dispose()`).

mod controls;
mod renderer;
mod scene;
mod stream;
mod ui;

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use js_sys::{Array, Object, Reflect};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    AbortController, Document, Event, HtmlCanvasElement, HtmlElement, IntersectionObserver,
    IntersectionObserverEntry, RequestCache, RequestCredentials, RequestInit, RequestRedirect,
    ResizeObserver, Response, WebGl2RenderingContext as Gl, WebGlContextEvent, WebglLoseContext,
    Window, console,
};

use crate::controls::attach_canvas_controls;
use crate::renderer::GlRenderer;
use crate::scene::{SceneState, ViewPreset};
use crate::stream::{js_err_to_string, read_glb_response};
use crate::ui::ViewerDom;

thread_local! {
    /// Reserve before fetch so a tab has at most one active download, model, and WebGL context.
    static MODEL_IN_USE: Cell<bool> = const { Cell::new(false) };
}

type CleanupHooks = Rc<RefCell<Vec<Box<dyn FnOnce()>>>>;
type DrawRafSlot = Rc<RefCell<Option<Closure<dyn FnMut()>>>>;

/// LIFO reverse-order cleanup stack where every hook executes even if one panics or fails.
#[derive(Clone, Default)]
pub(crate) struct CleanupStack {
    hooks: CleanupHooks,
}

impl CleanupStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, f: impl FnOnce() + 'static) {
        self.hooks.borrow_mut().push(Box::new(f));
    }

    pub fn run_all_reverse(&self) {
        let mut stack = std::mem::take(&mut *self.hooks.borrow_mut());
        while let Some(release) = stack.pop() {
            if let Err(err) = catch_unwind(AssertUnwindSafe(release)) {
                #[cfg(target_arch = "wasm32")]
                console::warn_2(
                    &JsValue::from_str("3D cleanup"),
                    &JsValue::from_str(&format!("{err:?}")),
                );
                #[cfg(not(target_arch = "wasm32"))]
                let _ = err;
            }
        }
    }
}

/// Compute drawing buffer dimensions capped at 1600 px per side, 1.2M total pixels, and DPR <= 2.
pub fn compute_buffer_size(w: f64, h: f64, dpr: f64) -> (u32, u32) {
    let w = w.max(1.0);
    let h = h.max(1.0);
    let dpr = if dpr.is_finite() && dpr > 0.0 {
        dpr
    } else {
        1.0
    };
    let ratio = dpr
        .min(2.0)
        .min(1600.0 / w.max(h))
        .min((1_200_000.0 / (w * h)).sqrt());
    let mut bw = ((w * ratio).floor() as u32).clamp(1, 1600);
    let mut bh = ((h * ratio).floor() as u32).clamp(1, 1600);
    if (bw as u64) * (bh as u64) > 1_200_000 {
        let scale = (1_200_000.0 / ((bw as f64) * (bh as f64))).sqrt();
        bw = ((bw as f64 * scale).floor() as u32).max(1);
        bh = ((bh as f64 * scale).floor() as u32).max(1);
    }
    (bw, bh)
}

fn make_dispose_handle(on_dispose: impl FnMut() + 'static) -> JsValue {
    let obj = Object::new();
    let cb = Closure::<dyn FnMut()>::new(on_dispose);
    let _ = Reflect::set(&obj, &JsValue::from_str("dispose"), &cb.into_js_value());
    obj.into()
}

/// Mount the interactive WebGL2 PBR 3D GLB viewer into `container`.
///
/// Returns a JS object `{ dispose(): void }` that cancels any in-flight fetch,
/// releases all DOM/observer/WebGL resources in reverse order, calls `WEBGL_lose_context.loseContext()`,
/// and frees the single-viewer lock.
#[wasm_bindgen]
pub fn mount_model_viewer(container: HtmlElement, src: String, title: String) -> JsValue {
    let Some(window) = web_sys::window() else {
        return make_dispose_handle(|| {});
    };
    let Some(doc) = window.document() else {
        return make_dispose_handle(|| {});
    };

    let dom = match ViewerDom::mount(&doc, &container) {
        Ok(d) => Rc::new(d),
        Err(msg) => {
            console::warn_2(&JsValue::from_str("3D viewer mount failed"), &JsValue::from_str(&msg));
            return make_dispose_handle(|| {});
        }
    };

    // Single-viewer lock checked BEFORE fetch or WebGL allocation.
    if MODEL_IN_USE.with(Cell::get) {
        dom.show_error(
            &doc,
            "Only one 3D model can be open at a time in this tab. Close the other viewer, then reopen this file.",
        );
        let dom_c = Rc::clone(&dom);
        return make_dispose_handle(move || {
            dom_c.unmount_root();
        });
    }
    MODEL_IN_USE.with(|flag| flag.set(true));

    let disposed = Rc::new(Cell::new(false));
    let cleanup = CleanupStack::new();

    // Pushed first so LIFO reverse-order cleanup releases the tab lock LAST.
    cleanup.push(|| {
        MODEL_IN_USE.with(|flag| flag.set(false));
    });

    let dispose_resources: Rc<dyn Fn()> = {
        let disposed = Rc::clone(&disposed);
        let cleanup = cleanup.clone();
        Rc::new(move || {
            if disposed.replace(true) {
                return;
            }
            cleanup.run_all_reverse();
        })
    };

    let failed: Rc<dyn Fn(String)> = {
        let disposed = Rc::clone(&disposed);
        let dispose_res = Rc::clone(&dispose_resources);
        let dom = Rc::clone(&dom);
        let doc = doc.clone();
        Rc::new(move |msg: String| {
            if disposed.get() {
                return;
            }
            dispose_res();
            dom.show_error(&doc, &msg);
        })
    };

    // Optional expected file size from container `data-size` attribute.
    let expected_size = match container.get_attribute("data-size") {
        Some(raw) if !raw.trim().is_empty() => match raw.trim().parse::<usize>() {
            Ok(n) => Some(n),
            Err(_) => {
                failed("Invalid 3D model size.".into());
                let dom_c = Rc::clone(&dom);
                return make_dispose_handle(move || {
                    dom_c.unmount_root();
                });
            }
        },
        _ => None,
    };

    let ac = match AbortController::new() {
        Ok(ac) => ac,
        Err(e) => {
            failed(js_err_to_string(e));
            let dom_c = Rc::clone(&dom);
            return make_dispose_handle(move || {
                dom_c.unmount_root();
            });
        }
    };
    {
        let ac_c = ac.clone();
        cleanup.push(move || {
            ac_c.abort();
        });
    }

    // 20-second download timeout matching model-viewer.tsx.
    let timeout_id = Rc::new(Cell::new(0_i32));
    {
        let failed_c = Rc::clone(&failed);
        let cb = Closure::<dyn FnMut()>::new(move || {
            failed_c(
                "3D model download timed out. Close and reopen the file to retry.".to_string(),
            );
        });
        if let Ok(id) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            20_000,
        ) {
            timeout_id.set(id);
            let win_c = window.clone();
            let tid_c = Rc::clone(&timeout_id);
            cleanup.push(move || {
                let id = tid_c.replace(0);
                if id != 0 {
                    win_c.clear_timeout_with_handle(id);
                }
                drop(cb);
            });
        }
    }

    // Async fetch -> stream -> validate -> WebGL2 PBR setup
    {
        let window = window.clone();
        let doc = doc.clone();
        let dom = Rc::clone(&dom);
        let disposed = Rc::clone(&disposed);
        let cleanup = cleanup.clone();
        let failed = Rc::clone(&failed);
        let timeout_id = Rc::clone(&timeout_id);

        spawn_local(async move {
            let result = boot_viewer(
                &window,
                &doc,
                &dom,
                &src,
                &title,
                expected_size,
                &ac,
                &timeout_id,
                &disposed,
                &cleanup,
                &failed,
            )
            .await;
            if let Err(msg) = result {
                failed(msg);
            }
        });
    }

    let dispose_res_handle = Rc::clone(&dispose_resources);
    let dom_handle = Rc::clone(&dom);
    make_dispose_handle(move || {
        dispose_res_handle();
        dom_handle.unmount_root();
    })
}

#[allow(clippy::too_many_arguments)]
async fn boot_viewer(
    window: &Window,
    doc: &Document,
    dom: &Rc<ViewerDom>,
    src: &str,
    title: &str,
    expected_size: Option<usize>,
    ac: &AbortController,
    timeout_id: &Rc<Cell<i32>>,
    disposed: &Rc<Cell<bool>>,
    cleanup: &CleanupStack,
    failed: &Rc<dyn Fn(String)>,
) -> Result<(), String> {
    let init = RequestInit::new();
    init.set_signal(Some(&ac.signal()));
    init.set_credentials(RequestCredentials::SameOrigin);
    init.set_cache(RequestCache::NoStore);
    init.set_redirect(RequestRedirect::Error);

    let res_val = JsFuture::from(window.fetch_with_str_and_init(src, &init))
        .await
        .map_err(js_err_to_string)?;
    let res: Response = res_val
        .dyn_into()
        .map_err(|_| "Could not load this 3D model.".to_string())?;
    let bytes = read_glb_response(res, expected_size).await?;
    if disposed.get() {
        return Ok(());
    }

    let tid = timeout_id.replace(0);
    if tid != 0 {
        window.clear_timeout_with_handle(tid);
    }

    let glb = perch_glb::validate_glb_bytes(&bytes).map_err(|e| e.to_string())?;
    if disposed.get() {
        return Ok(());
    }

    let canvas: HtmlCanvasElement = doc
        .create_element("canvas")
        .map_err(|_| "Failed to create canvas.".to_string())?
        .dyn_into()
        .map_err(|_| "Failed to cast canvas.".to_string())?;
    {
        let canvas_rm = canvas.clone();
        cleanup.push(move || {
            canvas_rm.remove();
        });
    }

    let ctx_opts = Object::new();
    let _ = Reflect::set(&ctx_opts, &JsValue::from_str("antialias"), &JsValue::FALSE);
    let _ = Reflect::set(&ctx_opts, &JsValue::from_str("alpha"), &JsValue::FALSE);
    let _ = Reflect::set(
        &ctx_opts,
        &JsValue::from_str("powerPreference"),
        &JsValue::from_str("default"),
    );

    let gl_val = canvas
        .get_context_with_context_options("webgl2", &ctx_opts)
        .map_err(|_| "WebGL 2 is not available in this browser.".to_string())?
        .ok_or_else(|| "WebGL 2 is not available in this browser.".to_string())?;
    let gl: Gl = gl_val
        .dyn_into()
        .map_err(|_| "WebGL 2 is not available in this browser.".to_string())?;

    let lose_val = gl
        .get_extension("WEBGL_lose_context")
        .map_err(|_| "This browser cannot safely release a 3D viewer context.".to_string())?
        .ok_or_else(|| "This browser cannot safely release a 3D viewer context.".to_string())?;
    let lose: WebglLoseContext = lose_val.unchecked_into();
    {
        let gl_c = gl.clone();
        let lose_c = lose.clone();
        cleanup.push(move || {
            if !gl_c.is_context_lost() {
                lose_c.lose_context();
            }
        });
    }

    let renderer = Rc::new(RefCell::new(GlRenderer::new(gl.clone(), &bytes, &glb)?));
    {
        let renderer_c = Rc::clone(&renderer);
        cleanup.push(move || {
            renderer_c.borrow_mut().dispose();
        });
    }

    // Listen for unexpected WebGL context loss (removed before explicit lose_context() in LIFO order).
    {
        let failed_c = Rc::clone(failed);
        let cb = Closure::<dyn FnMut(WebGlContextEvent)>::new(move |e: WebGlContextEvent| {
            e.prevent_default();
            failed_c("WebGL context was lost. Close and reopen this file to reload.".to_string());
        });
        let _ =
            canvas.add_event_listener_with_callback("webglcontextlost", cb.as_ref().unchecked_ref());
        let canvas_rm = canvas.clone();
        cleanup.push(move || {
            let _ = canvas_rm.remove_event_listener_with_callback(
                "webglcontextlost",
                cb.as_ref().unchecked_ref(),
            );
            drop(cb);
        });
    }

    canvas.set_class_name("model-canvas");
    let _ = canvas.set_attribute("aria-label", &format!("3D model: {title}"));
    canvas.set_tab_index(0);

    let scene = Rc::new(RefCell::new(SceneState::from_glb(&bytes, &glb)));
    drop(bytes);

    let raf_id = Rc::new(Cell::new(0_i32));
    let visible = Rc::new(Cell::new(true));

    let draw_now: Rc<dyn Fn()> = {
        let gl_c = gl.clone();
        let renderer_c = Rc::clone(&renderer);
        let scene_c = Rc::clone(&scene);
        let disposed_c = Rc::clone(disposed);
        let failed_c = Rc::clone(failed);
        Rc::new(move || {
            if disposed_c.get() {
                return;
            }
            if gl_c.is_context_lost() {
                failed_c(
                    "WebGL context was lost. Close and reopen this file to reload.".to_string(),
                );
                return;
            }
            let res = {
                let sc = scene_c.borrow();
                let ren = renderer_c.borrow();
                ren.render(&sc)
            };
            if let Err(msg) = res {
                failed_c(msg);
            }
        })
    };

    // On-demand render scheduler: pauses when offscreen, hidden, or idle.
    let draw_raf_cb: DrawRafSlot = Rc::new(RefCell::new(None));
    {
        let raf_c = Rc::clone(&raf_id);
        let disposed_c = Rc::clone(disposed);
        let visible_c = Rc::clone(&visible);
        let doc_c = doc.clone();
        let draw_c = Rc::clone(&draw_now);
        let cb = Closure::<dyn FnMut()>::new(move || {
            raf_c.set(0);
            if disposed_c.get() || !visible_c.get() || doc_c.hidden() {
                return;
            }
            draw_c();
        });
        *draw_raf_cb.borrow_mut() = Some(cb);
    }

    let request_draw: Rc<dyn Fn()> = {
        let win_c = window.clone();
        let doc_c = doc.clone();
        let disposed_c = Rc::clone(disposed);
        let visible_c = Rc::clone(&visible);
        let raf_c = Rc::clone(&raf_id);
        let cb_slot = Rc::clone(&draw_raf_cb);
        Rc::new(move || {
            if disposed_c.get() || raf_c.get() != 0 || !visible_c.get() || doc_c.hidden() {
                return;
            }
            if let Some(ref cb) = *cb_slot.borrow()
                && let Ok(id) = win_c.request_animation_frame(cb.as_ref().unchecked_ref())
            {
                raf_c.set(id);
            }
        })
    };

    {
        let win_c = window.clone();
        let raf_c = Rc::clone(&raf_id);
        let cb_slot = Rc::clone(&draw_raf_cb);
        cleanup.push(move || {
            let id = raf_c.replace(0);
            if id != 0 {
                let _ = win_c.cancel_animation_frame(id);
            }
            *cb_slot.borrow_mut() = None;
        });
    }

    // Orbit, pan, pinch, and wheel input
    attach_canvas_controls(&canvas, Rc::clone(&scene), Rc::clone(&request_draw), cleanup);

    // Pause/resume when tab visibility changes
    {
        let req = Rc::clone(&request_draw);
        let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
            req();
        });
        let _ =
            doc.add_event_listener_with_callback("visibilitychange", cb.as_ref().unchecked_ref());
        let doc_rm = doc.clone();
        cleanup.push(move || {
            let _ = doc_rm.remove_event_listener_with_callback(
                "visibilitychange",
                cb.as_ref().unchecked_ref(),
            );
            drop(cb);
        });
    }

    // Pause/resume when scrolled offscreen
    {
        let visible_c = Rc::clone(&visible);
        let req = Rc::clone(&request_draw);
        let cb = Closure::<dyn FnMut(Array)>::new(move |entries: Array| {
            if let Some(first) = entries.get(0).dyn_ref::<IntersectionObserverEntry>() {
                visible_c.set(first.is_intersecting());
                req();
            }
        });
        let io = IntersectionObserver::new(cb.as_ref().unchecked_ref())
            .map_err(|_| "Failed to create IntersectionObserver.".to_string())?;
        io.observe(&dom.stage);
        let io_rm = io.clone();
        cleanup.push(move || {
            io_rm.disconnect();
            drop(cb);
        });
    }

    // ResizeObserver with 1.2M px / 1600px per-side drawing buffer cap
    let resize_fn: Rc<dyn Fn()> = {
        let stage_c = dom.stage.clone();
        let canvas_c = canvas.clone();
        let win_c = window.clone();
        let renderer_c = Rc::clone(&renderer);
        let scene_c = Rc::clone(&scene);
        let req = Rc::clone(&request_draw);
        let disposed_c = Rc::clone(disposed);
        Rc::new(move || {
            if disposed_c.get() {
                return;
            }
            let w = stage_c.client_width().max(1) as f64;
            let h = stage_c.client_height().max(1) as f64;
            let dpr = win_c.device_pixel_ratio();
            let (bw, bh) = compute_buffer_size(w, h, dpr);
            if canvas_c.width() != bw {
                canvas_c.set_width(bw);
            }
            if canvas_c.height() != bh {
                canvas_c.set_height(bh);
            }
            renderer_c.borrow().set_viewport(bw, bh);
            scene_c.borrow_mut().camera.aspect = (w / h) as f32;
            req();
        })
    };

    let ro = {
        let resize_c = Rc::clone(&resize_fn);
        let disposed_c = Rc::clone(disposed);
        let cb = Closure::<dyn FnMut(Array)>::new(move |_: Array| {
            if !disposed_c.get() {
                resize_c();
            }
        });
        let ro = ResizeObserver::new(cb.as_ref().unchecked_ref())
            .map_err(|_| "Failed to create ResizeObserver.".to_string())?;
        let ro_rm = ro.clone();
        cleanup.push(move || {
            ro_rm.disconnect();
            drop(cb);
        });
        ro
    };

    dom.stage.set_text_content(None);
    dom.stage
        .append_child(&canvas)
        .map_err(|_| "Failed to mount canvas.".to_string())?;
    ro.observe(&dom.stage);
    resize_fn();
    scene.borrow_mut().set_view(ViewPreset::Iso);
    draw_now();

    if disposed.get() {
        return Ok(());
    }

    dom.build_ready_controls(
        window,
        doc,
        title,
        Rc::clone(&scene),
        Rc::clone(&request_draw),
        Rc::clone(&resize_fn),
        Rc::clone(disposed),
        cleanup,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_size_respects_1600px_and_1_2m_pixel_caps() {
        for (w, h, dpr) in [
            (1360.0, 420.0, 2.0),
            (3840.0, 2160.0, 2.0),
            (2560.0, 1440.0, 3.0),
            (390.0, 380.0, 3.0),
            (1.0, 1.0, 1.0),
            (2000.0, 2000.0, 1.0),
        ] {
            let (bw, bh) = compute_buffer_size(w, h, dpr);
            assert!(bw >= 1 && bw <= 1600, "bw={bw} for ({w},{h},{dpr})");
            assert!(bh >= 1 && bh <= 1600, "bh={bh} for ({w},{h},{dpr})");
            assert!(
                (bw as u64) * (bh as u64) <= 1_200_000,
                "pixels={} > 1.2M for ({w},{h},{dpr})",
                (bw as u64) * (bh as u64)
            );
        }
    }

    #[test]
    fn cleanup_stack_runs_in_reverse_order_even_on_panic() {
        let order = Rc::new(RefCell::new(Vec::<u32>::new()));
        let stack = CleanupStack::new();
        {
            let o = Rc::clone(&order);
            stack.push(move || o.borrow_mut().push(1));
        }
        {
            let o = Rc::clone(&order);
            stack.push(move || {
                o.borrow_mut().push(2);
                panic!("simulated cleanup error");
            });
        }
        {
            let o = Rc::clone(&order);
            stack.push(move || o.borrow_mut().push(3));
        }
        stack.run_all_reverse();
        assert_eq!(*order.borrow(), vec![3, 2, 1]);
        stack.run_all_reverse();
        assert_eq!(*order.borrow(), vec![3, 2, 1]);
    }
}

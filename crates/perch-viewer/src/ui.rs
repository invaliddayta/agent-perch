//! XSS-safe DOM UI for the 3D model viewer: overlays, 5 camera presets, parts hide/isolate/show-all,
//! authored/radial explode slider + play/pause animation, and fullscreen + Escape handling.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{
    Document, Element, Event, HtmlButtonElement, HtmlElement, HtmlInputElement, KeyboardEvent,
    Window,
};

use crate::CleanupStack;
use crate::scene::{ExplodeMode, PartItem, SceneState, ViewPreset};

type CloseBtnSlot = Rc<RefCell<Option<(HtmlButtonElement, Closure<dyn FnMut(Event)>)>>>;
type FullscreenFnSlot = Rc<RefCell<Option<Rc<dyn Fn(bool)>>>>;
type RafStepSlot = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

pub struct ViewerDom {
    pub root: HtmlElement,
    pub stage_wrap: HtmlElement,
    pub stage: HtmlElement,
    overlay: RefCell<Option<HtmlElement>>,
    bar: RefCell<Option<HtmlElement>>,
    full_head: RefCell<Option<HtmlElement>>,
    fullscreen: Rc<Cell<bool>>,
}

impl ViewerDom {
    pub fn mount(doc: &Document, container: &HtmlElement) -> Result<Self, String> {
        container.set_text_content(None);

        let root = create_el(doc, "div", "model-view")?;
        set_attr(&root, "data-state", "loading");
        set_attr(&root, "data-parts", "0");
        set_attr(&root, "data-explode-mode", "none");
        set_attr(&root, "data-explode", "0");
        set_attr(&root, "data-hidden", "0");
        set_attr(&root, "data-fullscreen", "0");

        let stage_wrap = create_el(doc, "div", "model-stage-wrap")?;
        let stage = create_el(doc, "div", "model-stage")?;
        stage_wrap
            .append_child(&stage)
            .map_err(|_| "Failed to append stage.".to_string())?;

        let loading = create_el(doc, "p", "model-overlay small")?;
        set_attr(&loading, "role", "status");
        loading.set_text_content(Some("Loading 3D model\u{2026}"));
        stage_wrap
            .append_child(&loading)
            .map_err(|_| "Failed to append loading overlay.".to_string())?;

        root.append_child(&stage_wrap)
            .map_err(|_| "Failed to append stage wrap.".to_string())?;
        container
            .append_child(&root)
            .map_err(|_| "Failed to append model viewer root.".to_string())?;

        Ok(Self {
            root,
            stage_wrap,
            stage,
            overlay: RefCell::new(Some(loading)),
            bar: RefCell::new(None),
            full_head: RefCell::new(None),
            fullscreen: Rc::new(Cell::new(false)),
        })
    }

    pub fn clear_overlay(&self) {
        if let Some(el) = self.overlay.borrow_mut().take() {
            el.remove();
        }
    }

    pub fn show_error(&self, doc: &Document, message: &str) {
        self.clear_overlay();
        if let Some(bar) = self.bar.borrow_mut().take() {
            bar.remove();
        }
        if let Some(head) = self.full_head.borrow_mut().take() {
            head.remove();
        }
        self.fullscreen.set(false);
        let _ = self.root.class_list().remove_1("full");
        set_attr(&self.root, "data-state", "error");
        set_attr(&self.root, "data-parts", "0");
        set_attr(&self.root, "data-explode-mode", "none");
        set_attr(&self.root, "data-explode", "0");
        set_attr(&self.root, "data-hidden", "0");
        set_attr(&self.root, "data-fullscreen", "0");

        if let Ok(p) = create_el(doc, "p", "model-overlay err") {
            set_attr(&p, "role", "status");
            let text = if message.is_empty() {
                "Could not load this 3D model."
            } else {
                message
            };
            p.set_text_content(Some(text));
            let _ = self.stage_wrap.append_child(&p);
            *self.overlay.borrow_mut() = Some(p);
        }
    }

    pub fn unmount_root(&self) {
        self.root.remove();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_ready_controls(
        self: &Rc<Self>,
        window: &Window,
        doc: &Document,
        title: &str,
        scene: Rc<RefCell<SceneState>>,
        request_draw: Rc<dyn Fn()>,
        resize_fn: Rc<dyn Fn()>,
        disposed: Rc<Cell<bool>>,
        cleanup: &CleanupStack,
    ) -> Result<(), String> {
        self.clear_overlay();

        let (parts, explode_mode, summary) = {
            let sc = scene.borrow();
            (sc.parts.clone(), sc.explode_mode, sc.summary.clone())
        };

        set_attr(&self.root, "data-parts", &parts.len().to_string());
        set_attr(&self.root, "data-explode-mode", explode_mode.as_str());
        set_attr(&self.root, "data-explode", "0");
        set_attr(&self.root, "data-hidden", "0");
        set_attr(&self.root, "data-fullscreen", "0");

        let bar = create_el(doc, "div", "model-bar")?;
        let top_row = create_el(doc, "div", "model-row")?;

        // Camera view presets (Iso, Top, Bottom, Front, Side)
        let views_div = create_el(doc, "div", "model-views")?;
        set_attr(&views_div, "role", "group");
        set_attr(&views_div, "aria-label", "Camera views");
        for preset in ViewPreset::ALL {
            let btn = create_button(doc, "btn sm", preset.label())?;
            let scene_c = Rc::clone(&scene);
            let draw_c = Rc::clone(&request_draw);
            let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                scene_c.borrow_mut().set_view(preset);
                draw_c();
            });
            let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            let btn_rm = btn.clone();
            cleanup.push(move || {
                let _ = btn_rm
                    .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                drop(cb);
            });
            let _ = views_div.append_child(&btn);
        }
        let _ = top_row.append_child(&views_div);

        // Right-side actions: Parts toggle (if >1 part) + Expand button
        let actions_div = create_el(doc, "div", "model-actions")?;

        let parts_btn_opt: Option<HtmlButtonElement> = if parts.len() > 1 {
            let btn = create_button(doc, "btn sm", &format!("Parts ({})", parts.len()))?;
            set_attr(&btn, "aria-expanded", "false");
            let _ = actions_div.append_child(&btn);
            Some(btn)
        } else {
            None
        };

        let expand_btn = create_button(doc, "btn sm", "Expand")?;
        let _ = actions_div.append_child(&expand_btn);
        let _ = top_row.append_child(&actions_div);
        let _ = bar.append_child(&top_row);

        // Fullscreen toggle helper
        let set_fullscreen: Rc<dyn Fn(bool)> = {
            let dom = Rc::clone(self);
            let doc_c = doc.clone();
            let title_s = title.to_string();
            let expand_c = expand_btn.clone();
            let actions_c = actions_div.clone();
            let resize_c = Rc::clone(&resize_fn);
            let close_cb_slot: CloseBtnSlot = Rc::new(RefCell::new(None));
            let close_cb_cleanup = Rc::clone(&close_cb_slot);
            cleanup.push(move || {
                if let Some((btn, cb)) = close_cb_cleanup.borrow_mut().take() {
                    let _ = btn
                        .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    drop(cb);
                }
            });

            let set_fs_holder: FullscreenFnSlot = Rc::new(RefCell::new(None));
            let set_fs_holder_inner = Rc::clone(&set_fs_holder);
            let win_fs = window.clone();
            let pushed_history = Rc::new(Cell::new(false));
            let pushed_c = Rc::clone(&pushed_history);

            let set_fs: Rc<dyn Fn(bool)> = Rc::new(move |on: bool| {
                if dom.fullscreen.get() == on {
                    return;
                }
                dom.fullscreen.set(on);
                set_attr(&dom.root, "data-fullscreen", if on { "1" } else { "0" });
                if on {
                    if !pushed_c.get()
                        && let Ok(hist) = js_sys::Reflect::get(&win_fs, &"history".into())
                        && let Ok(push) = js_sys::Reflect::get(&hist, &"pushState".into())
                        && let Ok(f) = push.dyn_into::<js_sys::Function>()
                    {
                        let state = js_sys::Object::new();
                        let _ = js_sys::Reflect::set(
                            &state,
                            &"perchGlbFs".into(),
                            &wasm_bindgen::JsValue::TRUE,
                        );
                        let href = js_sys::Reflect::get(&win_fs, &"location".into())
                            .ok()
                            .and_then(|l| js_sys::Reflect::get(&l, &"href".into()).ok())
                            .unwrap_or(wasm_bindgen::JsValue::UNDEFINED);
                        if f.call3(&hist, &state, &"".into(), &href).is_ok() {
                            pushed_c.set(true);
                        }
                    }
                    let _ = dom.root.class_list().add_1("full");
                    expand_c.remove();
                    if dom.full_head.borrow().is_none()
                        && let Ok(head) = create_el(&doc_c, "div", "model-full-head")
                    {
                        if let Ok(span) = create_el(&doc_c, "span", "model-full-title") {
                            span.set_text_content(Some(&title_s));
                            let _ = head.append_child(&span);
                        }
                        if let Ok(close_btn) = create_button(&doc_c, "btn sm", "Close") {
                            let holder_c = Rc::clone(&set_fs_holder_inner);
                            let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                                if let Some(f) = holder_c.borrow().as_ref().cloned() {
                                    f(false);
                                }
                            });
                            let _ = close_btn.add_event_listener_with_callback(
                                "click",
                                cb.as_ref().unchecked_ref(),
                            );
                            if let Some((old_btn, old_cb)) =
                                close_cb_slot.borrow_mut().replace((close_btn.clone(), cb))
                            {
                                let _ = old_btn.remove_event_listener_with_callback(
                                    "click",
                                    old_cb.as_ref().unchecked_ref(),
                                );
                            }
                            let _ = head.append_child(&close_btn);
                        }
                        let _ = dom.root.insert_before(&head, Some(&dom.stage_wrap));
                        *dom.full_head.borrow_mut() = Some(head);
                    }
                } else {
                    let _ = dom.root.class_list().remove_1("full");
                    if let Some((btn, cb)) = close_cb_slot.borrow_mut().take() {
                        let _ = btn.remove_event_listener_with_callback(
                            "click",
                            cb.as_ref().unchecked_ref(),
                        );
                    }
                    if let Some(head) = dom.full_head.borrow_mut().take() {
                        head.remove();
                    }
                    if expand_c.parent_node().is_none() {
                        let _ = actions_c.append_child(&expand_c);
                    }
                    if pushed_c.replace(false)
                        && let Ok(hist) = js_sys::Reflect::get(&win_fs, &"history".into())
                        && let Ok(back) = js_sys::Reflect::get(&hist, &"back".into())
                        && let Ok(f) = back.dyn_into::<js_sys::Function>()
                    {
                        let _ = f.call0(&hist);
                    }
                }
                resize_c();
            });
            *set_fs_holder.borrow_mut() = Some(Rc::clone(&set_fs));
            // Browser/Android back gesture exits GLB fullscreen.
            {
                let dom_p = Rc::clone(self);
                let set_fs_p = Rc::clone(&set_fs);
                let pushed_p = Rc::clone(&pushed_history);
                let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                    if dom_p.fullscreen.get() {
                        pushed_p.set(false);
                        set_fs_p(false);
                    }
                });
                let _ =
                    window.add_event_listener_with_callback("popstate", cb.as_ref().unchecked_ref());
                let win_rm = window.clone();
                cleanup.push(move || {
                    let _ = win_rm
                        .remove_event_listener_with_callback("popstate", cb.as_ref().unchecked_ref());
                    drop(cb);
                });
            }
            // Break cycle on dispose
            let holder_drop = Rc::clone(&set_fs_holder);
            cleanup.push(move || {
                *holder_drop.borrow_mut() = None;
            });
            set_fs
        };

        // Expand button click
        {
            let set_fs = Rc::clone(&set_fullscreen);
            let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                set_fs(true);
            });
            let _ =
                expand_btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            let btn_rm = expand_btn.clone();
            cleanup.push(move || {
                let _ = btn_rm
                    .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                drop(cb);
            });
        }

        // Escape key exits fullscreen
        {
            let dom = Rc::clone(self);
            let set_fs = Rc::clone(&set_fullscreen);
            let cb = Closure::<dyn FnMut(KeyboardEvent)>::new(move |e: KeyboardEvent| {
                if dom.fullscreen.get() && e.key() == "Escape" {
                    e.prevent_default();
                    set_fs(false);
                }
            });
            let _ = window.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
            let win_rm = window.clone();
            cleanup.push(move || {
                let _ = win_rm
                    .remove_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
                drop(cb);
            });
        }

        // Explode slider + Play/Pause animation
        if explode_mode != ExplodeMode::None {
            self.build_explode_row(
                window,
                doc,
                &bar,
                title,
                Rc::clone(&scene),
                Rc::clone(&request_draw),
                Rc::clone(&disposed),
                cleanup,
            )?;
        }

        // Summary text (strictly literal textContent, XSS-safe)
        if !summary.is_empty() {
            let p = create_el(doc, "p", "small model-summary")?;
            p.set_text_content(Some(&summary));
            let _ = bar.append_child(&p);
        }

        // Parts panel (hide / isolate / show-all)
        if let Some(parts_btn) = parts_btn_opt {
            self.build_parts_panel(
                doc,
                &bar,
                parts_btn,
                &parts,
                Rc::clone(&scene),
                Rc::clone(&request_draw),
                cleanup,
            )?;
        }

        let _ = self.root.append_child(&bar);
        *self.bar.borrow_mut() = Some(bar);
        set_attr(&self.root, "data-state", "ready");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_explode_row(
        self: &Rc<Self>,
        window: &Window,
        doc: &Document,
        bar: &HtmlElement,
        title: &str,
        scene: Rc<RefCell<SceneState>>,
        request_draw: Rc<dyn Fn()>,
        disposed: Rc<Cell<bool>>,
        cleanup: &CleanupStack,
    ) -> Result<(), String> {
        let row = create_el(doc, "div", "model-row model-explode")?;
        let input_id = format!("ex-{title}");

        let label = create_el(doc, "label", "")?;
        set_attr(&label, "for", &input_id);
        label.set_text_content(Some("Explode"));
        let _ = row.append_child(&label);

        let input: HtmlInputElement = doc
            .create_element("input")
            .map_err(|_| "Failed to create range input.".to_string())?
            .dyn_into()
            .map_err(|_| "Failed to cast range input.".to_string())?;
        set_attr(&input, "id", &input_id);
        set_attr(&input, "type", "range");
        set_attr(&input, "min", "0");
        set_attr(&input, "max", "100");
        set_attr(&input, "step", "1");
        input.set_value("0");
        let _ = row.append_child(&input);

        let pct_span = create_el(doc, "span", "small model-pct")?;
        pct_span.set_text_content(Some("0%"));
        let _ = row.append_child(&pct_span);

        let play_btn = create_button(doc, "btn sm", "Play")?;
        set_attr(&play_btn, "aria-label", "Animate explode");
        let _ = row.append_child(&play_btn);

        let explode_val = Rc::new(Cell::new(0.0_f32));
        let playing = Rc::new(Cell::new(false));
        let play_raf = Rc::new(Cell::new(0_i32));
        let play_last = Rc::new(Cell::new(0.0_f64));
        let play_dir = Rc::new(Cell::new(1.0_f32));

        let apply_explode: Rc<dyn Fn(f32)> = {
            let root = self.root.clone();
            let input_c = input.clone();
            let pct_c = pct_span.clone();
            let scene_c = Rc::clone(&scene);
            let draw_c = Rc::clone(&request_draw);
            let val_c = Rc::clone(&explode_val);
            Rc::new(move |v: f32| {
                let clamped = v.clamp(0.0, 1.0);
                val_c.set(clamped);
                let pct = (clamped * 100.0).round() as i32;
                let pct_str = pct.to_string();
                input_c.set_value(&pct_str);
                pct_c.set_text_content(Some(&format!("{pct}%")));
                set_attr(&root, "data-explode", &pct_str);
                scene_c.borrow_mut().set_explode(clamped);
                draw_c();
            })
        };

        let stop_play: Rc<dyn Fn()> = {
            let win = window.clone();
            let playing_c = Rc::clone(&playing);
            let raf_c = Rc::clone(&play_raf);
            let btn_c = play_btn.clone();
            Rc::new(move || {
                playing_c.set(false);
                let id = raf_c.replace(0);
                if id != 0 {
                    let _ = win.cancel_animation_frame(id);
                }
                btn_c.set_text_content(Some("Play"));
                set_attr(&btn_c, "aria-label", "Animate explode");
            })
        };

        // Self-referential RAF closure for explode playback
        let step_cb: RafStepSlot = Rc::new(RefCell::new(None));
        {
            let step_slot = Rc::clone(&step_cb);
            let win = window.clone();
            let doc_c = doc.clone();
            let playing_c = Rc::clone(&playing);
            let raf_c = Rc::clone(&play_raf);
            let last_c = Rc::clone(&play_last);
            let dir_c = Rc::clone(&play_dir);
            let val_c = Rc::clone(&explode_val);
            let apply_c = Rc::clone(&apply_explode);
            let stop_c = Rc::clone(&stop_play);
            let disp_c = Rc::clone(&disposed);

            let cb = Closure::<dyn FnMut(f64)>::new(move |now: f64| {
                raf_c.set(0);
                if disp_c.get() || !playing_c.get() || doc_c.hidden() {
                    stop_c();
                    return;
                }
                let dt = ((now - last_c.get()) / 1000.0).clamp(0.0, 0.05) as f32;
                last_c.set(now);
                let next = (val_c.get() + dir_c.get() * dt * 0.55).clamp(0.0, 1.0);
                apply_c(next);
                if next <= 0.0 || next >= 1.0 {
                    stop_c();
                    return;
                }
                if let Some(ref closure) = *step_slot.borrow()
                    && let Ok(id) = win.request_animation_frame(closure.as_ref().unchecked_ref())
                {
                    raf_c.set(id);
                }
            });
            *step_cb.borrow_mut() = Some(cb);
        }

        // Clean up play RAF & break closure cycle on dispose
        {
            let win = window.clone();
            let raf_c = Rc::clone(&play_raf);
            let slot = Rc::clone(&step_cb);
            cleanup.push(move || {
                let id = raf_c.replace(0);
                if id != 0 {
                    let _ = win.cancel_animation_frame(id);
                }
                *slot.borrow_mut() = None;
            });
        }

        // Slider input handler
        {
            let input_c = input.clone();
            let stop_c = Rc::clone(&stop_play);
            let apply_c = Rc::clone(&apply_explode);
            let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                stop_c();
                if let Ok(v) = input_c.value().parse::<f32>() {
                    apply_c(v / 100.0);
                }
            });
            let _ = input.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref());
            let input_rm = input.clone();
            cleanup.push(move || {
                let _ = input_rm
                    .remove_event_listener_with_callback("input", cb.as_ref().unchecked_ref());
                drop(cb);
            });
        }

        // Play / Pause click handler
        {
            let win = window.clone();
            let playing_c = Rc::clone(&playing);
            let raf_c = Rc::clone(&play_raf);
            let last_c = Rc::clone(&play_last);
            let dir_c = Rc::clone(&play_dir);
            let val_c = Rc::clone(&explode_val);
            let stop_c = Rc::clone(&stop_play);
            let btn_c = play_btn.clone();
            let slot = Rc::clone(&step_cb);

            let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                if playing_c.get() {
                    stop_c();
                    return;
                }
                playing_c.set(true);
                dir_c.set(if val_c.get() >= 0.98 { -1.0 } else { 1.0 });
                let now = win
                    .performance()
                    .map(|p| p.now())
                    .unwrap_or(0.0);
                last_c.set(now);
                btn_c.set_text_content(Some("Pause"));
                set_attr(&btn_c, "aria-label", "Pause explode");
                if let Some(ref closure) = *slot.borrow()
                    && let Ok(id) = win.request_animation_frame(closure.as_ref().unchecked_ref())
                {
                    raf_c.set(id);
                }
            });
            let _ = play_btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            let btn_rm = play_btn.clone();
            cleanup.push(move || {
                let _ = btn_rm
                    .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                drop(cb);
            });
        }

        let _ = bar.append_child(&row);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_parts_panel(
        self: &Rc<Self>,
        doc: &Document,
        bar: &HtmlElement,
        parts_btn: HtmlButtonElement,
        parts: &[PartItem],
        scene: Rc<RefCell<SceneState>>,
        request_draw: Rc<dyn Fn()>,
        cleanup: &CleanupStack,
    ) -> Result<(), String> {
        let show_parts = Rc::new(Cell::new(false));
        let hidden = Rc::new(RefCell::new(HashSet::<String>::new()));
        let isolated = Rc::new(RefCell::new(Option::<String>::None));

        let panel = create_el(doc, "div", "model-parts")?;
        let head = create_el(doc, "div", "model-parts-head")?;
        let hint = create_el(doc, "span", "small")?;
        hint.set_text_content(Some("Tap a part to isolate, or hide individual parts."));
        let _ = head.append_child(&hint);

        let show_all_btn = create_button(doc, "link", "Show all")?;
        let _ = panel.append_child(&head);

        let list = create_el(doc, "div", "model-parts-list")?;

        struct PartRowDom {
            id: String,
            label: String,
            row: HtmlElement,
            name_btn: HtmlButtonElement,
            hide_btn: HtmlButtonElement,
        }

        let mut rows = Vec::with_capacity(parts.len());
        for part in parts {
            let row = create_el(doc, "div", "model-part")?;
            let name_btn = create_button(doc, "model-part-name", "")?;
            set_attr(&name_btn, "title", &format!("Isolate {}", part.label));

            let swatch = create_el(doc, "span", "model-swatch")?;
            let _ = swatch.style().set_property("background", &part.color);
            let _ = name_btn.append_child(&swatch);

            let lbl = create_el(doc, "span", "model-label")?;
            lbl.set_text_content(Some(&part.label));
            let _ = name_btn.append_child(&lbl);

            if let Some(ref group) = part.group {
                let grp = create_el(doc, "span", "small model-group")?;
                grp.set_text_content(Some(group));
                let _ = name_btn.append_child(&grp);
            }

            let hide_btn = create_button(doc, "btn sm model-hide-btn", "Hide")?;
            set_attr(&hide_btn, "aria-pressed", "false");

            let _ = row.append_child(&name_btn);
            let _ = row.append_child(&hide_btn);
            let _ = list.append_child(&row);

            rows.push(PartRowDom {
                id: part.id.clone(),
                label: part.label.clone(),
                row,
                name_btn,
                hide_btn,
            });
        }
        let _ = panel.append_child(&list);

        let rows_rc = Rc::new(rows);
        let parts_count = parts.len();

        let sync_parts_ui: Rc<dyn Fn()> = {
            let root = self.root.clone();
            let hidden_c = Rc::clone(&hidden);
            let isolated_c = Rc::clone(&isolated);
            let rows_c = Rc::clone(&rows_rc);
            let parts_btn_c = parts_btn.clone();
            let head_c = head.clone();
            let show_all_c = show_all_btn.clone();
            let scene_c = Rc::clone(&scene);
            let draw_c = Rc::clone(&request_draw);

            Rc::new(move || {
                let hid = hidden_c.borrow();
                let iso = isolated_c.borrow();
                let hidden_count = if iso.is_some() {
                    parts_count.saturating_sub(1)
                } else {
                    hid.len()
                };

                set_attr(&root, "data-hidden", &hidden_count.to_string());
                let btn_text = if hidden_count > 0 {
                    format!("Parts ({parts_count}) \u{00b7} {hidden_count} hidden")
                } else {
                    format!("Parts ({parts_count})")
                };
                parts_btn_c.set_text_content(Some(&btn_text));

                if hidden_count > 0 {
                    if show_all_c.parent_node().is_none() {
                        let _ = head_c.append_child(&show_all_c);
                    }
                } else {
                    show_all_c.remove();
                }

                for r in rows_c.iter() {
                    let is_iso = iso.as_deref() == Some(r.id.as_str());
                    let is_hidden = match iso.as_deref() {
                        Some(iso_id) => r.id != iso_id,
                        None => hid.contains(&r.id),
                    };
                    if is_hidden {
                        let _ = r.row.class_list().add_1("off");
                    } else {
                        let _ = r.row.class_list().remove_1("off");
                    }
                    if is_iso {
                        let _ = r.row.class_list().add_1("iso");
                    } else {
                        let _ = r.row.class_list().remove_1("iso");
                    }
                    let btn_title = if is_iso {
                        "Show all parts".to_string()
                    } else {
                        format!("Isolate {}", r.label)
                    };
                    set_attr(&r.name_btn, "title", &btn_title);
                    r.hide_btn.set_text_content(Some(if is_hidden { "Show" } else { "Hide" }));
                    set_attr(&r.hide_btn, "aria-pressed", if is_hidden { "true" } else { "false" });
                }

                scene_c
                    .borrow_mut()
                    .apply_visibility(&hid, iso.as_deref());
                drop(hid);
                drop(iso);
                draw_c();
            })
        };

        // Wire per-part isolate & hide buttons
        for r in rows_rc.iter() {
            // Isolate click
            {
                let id = r.id.clone();
                let isolated_c = Rc::clone(&isolated);
                let sync_c = Rc::clone(&sync_parts_ui);
                let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                    {
                        let mut iso = isolated_c.borrow_mut();
                        if iso.as_deref() == Some(id.as_str()) {
                            *iso = None;
                        } else {
                            *iso = Some(id.clone());
                        }
                    }
                    sync_c();
                });
                let _ = r
                    .name_btn
                    .add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                let btn_rm = r.name_btn.clone();
                cleanup.push(move || {
                    let _ = btn_rm
                        .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    drop(cb);
                });
            }

            // Hide / Show click
            {
                let id = r.id.clone();
                let hidden_c = Rc::clone(&hidden);
                let isolated_c = Rc::clone(&isolated);
                let sync_c = Rc::clone(&sync_parts_ui);
                let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                    *isolated_c.borrow_mut() = None;
                    {
                        let mut hid = hidden_c.borrow_mut();
                        if !hid.remove(&id) {
                            hid.insert(id.clone());
                        }
                    }
                    sync_c();
                });
                let _ = r
                    .hide_btn
                    .add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                let btn_rm = r.hide_btn.clone();
                cleanup.push(move || {
                    let _ = btn_rm
                        .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    drop(cb);
                });
            }
        }

        // Show all click
        {
            let hidden_c = Rc::clone(&hidden);
            let isolated_c = Rc::clone(&isolated);
            let sync_c = Rc::clone(&sync_parts_ui);
            let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                hidden_c.borrow_mut().clear();
                *isolated_c.borrow_mut() = None;
                sync_c();
            });
            let _ =
                show_all_btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            let btn_rm = show_all_btn.clone();
            cleanup.push(move || {
                let _ = btn_rm
                    .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                drop(cb);
            });
        }

        // Parts toggle button click (insert/remove panel from bar to match Preact conditional render)
        {
            let show_c = Rc::clone(&show_parts);
            let bar_c = bar.clone();
            let panel_c = panel.clone();
            let btn_c = parts_btn.clone();
            let cb = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                let next = !show_c.get();
                show_c.set(next);
                set_attr(&btn_c, "aria-expanded", if next { "true" } else { "false" });
                if next {
                    let _ = btn_c.class_list().add_1("on");
                    if panel_c.parent_node().is_none() {
                        let _ = bar_c.append_child(&panel_c);
                    }
                } else {
                    let _ = btn_c.class_list().remove_1("on");
                    panel_c.remove();
                }
            });
            let _ = parts_btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            let btn_rm = parts_btn.clone();
            cleanup.push(move || {
                let _ = btn_rm
                    .remove_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                drop(cb);
            });
        }

        Ok(())
    }
}

fn create_el(doc: &Document, tag: &str, class: &str) -> Result<HtmlElement, String> {
    let el: HtmlElement = doc
        .create_element(tag)
        .map_err(|_| format!("Failed to create <{tag}>."))?
        .dyn_into()
        .map_err(|_| format!("Failed to cast <{tag}>."))?;
    if !class.is_empty() {
        el.set_class_name(class);
    }
    Ok(el)
}

fn create_button(doc: &Document, class: &str, text: &str) -> Result<HtmlButtonElement, String> {
    let btn: HtmlButtonElement = doc
        .create_element("button")
        .map_err(|_| "Failed to create <button>.".to_string())?
        .dyn_into()
        .map_err(|_| "Failed to cast <button>.".to_string())?;
    set_attr(&btn, "type", "button");
    if !class.is_empty() {
        btn.set_class_name(class);
    }
    if !text.is_empty() {
        btn.set_text_content(Some(text));
    }
    Ok(btn)
}

fn set_attr(el: &Element, name: &str, value: &str) {
    let _ = el.set_attribute(name, value);
}

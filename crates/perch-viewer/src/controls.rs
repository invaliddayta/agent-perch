//! Pointer (mouse orbit/pan + 1-finger touch orbit + 2-finger pinch/pan) and wheel zoom bindings.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use glam::Vec2;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{Event, HtmlCanvasElement, PointerEvent, WheelEvent};

use crate::CleanupStack;
use crate::scene::SceneState;

#[derive(Default)]
struct PointerState {
    active: HashMap<i32, Vec2>,
    order: Vec<i32>,
    button: i16,
}

impl PointerState {
    fn upsert(&mut self, id: i32, pos: Vec2) {
        if !self.active.contains_key(&id) {
            self.order.push(id);
        }
        self.active.insert(id, pos);
    }

    fn remove(&mut self, id: i32) {
        self.active.remove(&id);
        self.order.retain(|&x| x != id);
    }

    fn first_two(&self) -> Option<(i32, Vec2, i32, Vec2)> {
        if self.order.len() < 2 {
            return None;
        }
        let id0 = self.order[0];
        let id1 = self.order[1];
        let p0 = *self.active.get(&id0)?;
        let p1 = *self.active.get(&id1)?;
        Some((id0, p0, id1, p1))
    }
}

pub fn attach_canvas_controls(
    canvas: &HtmlCanvasElement,
    scene: Rc<RefCell<SceneState>>,
    request_draw: Rc<dyn Fn()>,
    cleanup: &CleanupStack,
) {
    let pstate = Rc::new(RefCell::new(PointerState::default()));

    // pointerdown
    {
        let canvas_el = canvas.clone();
        let pstate = Rc::clone(&pstate);
        let cb = Closure::<dyn FnMut(PointerEvent)>::new(move |e: PointerEvent| {
            let _ = canvas_el.set_pointer_capture(e.pointer_id());
            let mut st = pstate.borrow_mut();
            let pos = Vec2::new(e.client_x() as f32, e.client_y() as f32);
            if st.active.is_empty() {
                st.button = e.button();
            }
            st.upsert(e.pointer_id(), pos);
        });
        let _ = canvas.add_event_listener_with_callback("pointerdown", cb.as_ref().unchecked_ref());
        let canvas_rm = canvas.clone();
        cleanup.push(move || {
            let _ = canvas_rm
                .remove_event_listener_with_callback("pointerdown", cb.as_ref().unchecked_ref());
            drop(cb);
        });
    }

    // pointermove
    {
        let canvas_el = canvas.clone();
        let pstate = Rc::clone(&pstate);
        let scene = Rc::clone(&scene);
        let request_draw = Rc::clone(&request_draw);
        let cb = Closure::<dyn FnMut(PointerEvent)>::new(move |e: PointerEvent| {
            let id = e.pointer_id();
            let new_pos = Vec2::new(e.client_x() as f32, e.client_y() as f32);
            let vh = canvas_el.client_height().max(1) as f32;

            let mut st = pstate.borrow_mut();
            let Some(&old_pos) = st.active.get(&id) else {
                return;
            };

            if st.order.len() == 1 {
                let delta = new_pos - old_pos;
                st.active.insert(id, new_pos);
                let button = st.button;
                drop(st);

                if delta.length_squared() > 0.0 {
                    let mut sc = scene.borrow_mut();
                    if button == 1 || button == 2 || e.shift_key() {
                        sc.camera.pan_delta(delta.x, delta.y, vh);
                    } else {
                        sc.camera.orbit_delta(delta.x, delta.y, vh);
                    }
                    drop(sc);
                    request_draw();
                }
            } else if let Some((id0, old0, id1, old1)) = st.first_two() {
                st.active.insert(id, new_pos);
                if id != id0 && id != id1 {
                    return;
                }
                let new0 = if id == id0 { new_pos } else { old0 };
                let new1 = if id == id1 { new_pos } else { old1 };
                drop(st);

                let old_dist = (old1 - old0).length();
                let new_dist = (new1 - new0).length();
                let old_mid = (old0 + old1) * 0.5;
                let new_mid = (new0 + new1) * 0.5;
                let pan = new_mid - old_mid;

                let mut sc = scene.borrow_mut();
                if old_dist > 1.0 && new_dist > 1.0 {
                    sc.camera.zoom_factor(old_dist / new_dist);
                }
                if pan.length_squared() > 0.0 {
                    sc.camera.pan_delta(pan.x, pan.y, vh);
                }
                drop(sc);
                request_draw();
            }
        });
        let _ = canvas.add_event_listener_with_callback("pointermove", cb.as_ref().unchecked_ref());
        let canvas_rm = canvas.clone();
        cleanup.push(move || {
            let _ = canvas_rm
                .remove_event_listener_with_callback("pointermove", cb.as_ref().unchecked_ref());
            drop(cb);
        });
    }

    // pointerup & pointercancel
    for event_name in ["pointerup", "pointercancel"] {
        let canvas_el = canvas.clone();
        let pstate = Rc::clone(&pstate);
        let cb = Closure::<dyn FnMut(PointerEvent)>::new(move |e: PointerEvent| {
            pstate.borrow_mut().remove(e.pointer_id());
            let _ = canvas_el.release_pointer_capture(e.pointer_id());
        });
        let _ = canvas.add_event_listener_with_callback(event_name, cb.as_ref().unchecked_ref());
        let canvas_rm = canvas.clone();
        cleanup.push(move || {
            let _ = canvas_rm
                .remove_event_listener_with_callback(event_name, cb.as_ref().unchecked_ref());
            drop(cb);
        });
    }

    // wheel zoom
    {
        let scene = Rc::clone(&scene);
        let request_draw = Rc::clone(&request_draw);
        let cb = Closure::<dyn FnMut(WheelEvent)>::new(move |e: WheelEvent| {
            e.prevent_default();
            let dy = e.delta_y() as f32;
            if dy.abs() < 1e-6 {
                return;
            }
            let factor = if dy > 0.0 { 1.1 } else { 1.0 / 1.1 };
            scene.borrow_mut().camera.zoom_factor(factor);
            request_draw();
        });
        let _ = canvas.add_event_listener_with_callback("wheel", cb.as_ref().unchecked_ref());
        let canvas_rm = canvas.clone();
        cleanup.push(move || {
            let _ =
                canvas_rm.remove_event_listener_with_callback("wheel", cb.as_ref().unchecked_ref());
            drop(cb);
        });
    }

    // prevent context menu on right-drag pan
    {
        let cb = Closure::<dyn FnMut(Event)>::new(move |e: Event| {
            e.prevent_default();
        });
        let _ = canvas.add_event_listener_with_callback("contextmenu", cb.as_ref().unchecked_ref());
        let canvas_rm = canvas.clone();
        cleanup.push(move || {
            let _ = canvas_rm
                .remove_event_listener_with_callback("contextmenu", cb.as_ref().unchecked_ref());
            drop(cb);
        });
    }
}

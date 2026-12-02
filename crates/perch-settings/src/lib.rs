//! The dashboard's Settings view, loaded lazily (`window.perchSettings`). perch-ui renders a host
//! element on the Settings route and calls [`mount`] with it once this module is in, [`update`]
//! with every new state snapshot and [`unmount`] when the route leaves. The view keeps its own
//! state (in the TS UI and before the split: the app's `settings` state) across visits.

#[cfg(target_arch = "wasm32")]
mod view;

#[cfg(target_arch = "wasm32")]
pub use web::*;

#[cfg(target_arch = "wasm32")]
mod web {
    use super::view;
    use perch_ui::types::Snapshot;
    use perch_ui::web::dom::{Root, set_render_fn};
    use std::cell::RefCell;
    use wasm_bindgen::prelude::*;

    pub struct App {
        pub settings: view::State,
    }

    struct Page {
        root: Root,
        raw: String,
        snap: Snapshot,
    }

    thread_local! {
        static APP: RefCell<App> = RefCell::new(App { settings: view::State::new() });
        static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
    }

    /// Run `f` with the view state. Never call it again from inside `f`.
    pub fn with<R>(f: impl FnOnce(&mut App) -> R) -> R {
        APP.with(|a| f(&mut a.borrow_mut()))
    }

    fn render() {
        PAGE.with(|p| {
            if let Some(p) = p.borrow_mut().as_mut() {
                let tree = with(|a| view::view(a, &p.snap));
                p.root.render(tree);
            }
        });
    }

    /// Show Settings in `host` (its content is replaced) with the snapshot `raw` (JSON).
    #[wasm_bindgen]
    pub fn mount(host: web_sys::Element, raw: String) {
        let Ok(snap) = Snapshot::parse(&raw) else {
            return;
        };
        PAGE.with(|p| {
            *p.borrow_mut() = Some(Page {
                root: Root::new(host),
                raw,
                snap,
            })
        });
        set_render_fn(render);
        view::open();
        render();
    }

    /// A new state snapshot (JSON).
    #[wasm_bindgen]
    pub fn update(raw: String) {
        let changed = PAGE.with(|p| {
            let mut p = p.borrow_mut();
            let Some(p) = p.as_mut() else { return false };
            if p.raw == raw {
                return false;
            }
            let Ok(snap) = Snapshot::parse(&raw) else {
                return false;
            };
            p.raw = raw;
            p.snap = snap;
            true
        });
        if changed {
            render();
        }
    }

    /// Settings left the page.
    #[wasm_bindgen]
    pub fn unmount() {
        view::close();
        let page = PAGE.with(|p| p.borrow_mut().take());
        drop(page);
        perch_ui::web::dom::run_hooks();
    }
}

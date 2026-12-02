//! Browser side of the dashboard (wasm32 only).

pub mod app;
pub mod approvals;
pub mod attach;
pub mod chat;
pub mod devices;
pub mod dom;
pub mod lazy;
pub mod media_viewer;
pub mod overview;
pub mod reload;
pub mod reviews;
pub mod scheduled;
pub mod settings;
pub mod share;
pub mod sheet;
pub mod termview;
pub mod ui;
pub mod usage;
pub mod util;
pub mod voice;

#[cfg(feature = "app")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    app::start();
}

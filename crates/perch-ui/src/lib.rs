//! perch dashboard in the browser: Rust → WASM, `web-sys` directly, a tiny hand-written DOM
//! diff (`web::dom`), no framework. Port of the Preact UI in `web/src/*` of the TS baseline.
//!
//! Pure modules (unit-tested natively with `cargo test --lib`): `types`, `fmt`, `logic`, `md`,
//! `signal`, `voice_draft`. Browser glue lives in `web`
//! and only builds for `wasm32`.

pub mod fmt;
pub mod json;
pub mod logic;
pub mod md;
pub mod media_zoom;
pub mod signal;
pub mod types;
pub mod voice_draft;

#[cfg(target_arch = "wasm32")]
pub mod web;

//! perch's terminal, a separate wasm the dashboard (`perch-ui`) loads on first terminal open
//! (`window.perchTerm()`, set by the boot loader). Pure-Rust, replaces xterm.js: a `vte`-driven
//! screen model and the keyboard/mouse encoders (unit-tested natively), plus the browser engine
//! in `web` (the `/api/term` WebSocket, Canvas2D renderer, input) behind a small JS interface:
//! `mount(host, session, {font, active, onchange})` → `TermHandle`.

pub mod boxdraw;
pub mod keys;
pub mod screen;

pub use screen::{Cell, Color, Screen, Style};

#[cfg(target_arch = "wasm32")]
pub mod web;

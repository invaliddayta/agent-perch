//! perch Android engine (`libperch_android.so`): everything the app does except what Android only
//! exposes to Java (see `android/README.md` for the capability inventory).
//!
//! - [`http`]: HTTPS client (rustls/ring, webpki roots) used for every server call
//! - [`push`] + [`sse`]: the `/api/push` link (backoff 2..60 s, Last-Event-ID, hello/notify)
//! - [`trust`] + [`crypto`] + [`approval`]: trust pinning, P-256 verification, the phone's
//!   refusal checks, AES-256-GCM blob open, ECDH/HKDF/AES-GCM answer sealing, replay store
//! - [`updater`]: version check, SHA-256 verified APK download, install reports
//! - [`notify`]: notification channels, texts and intents
//! - [`share`]: files and text other apps share with perch, handed to the page's composer
//! - [`engine`]: the per-process state and the `call(op, json)` dispatcher the Java shim uses
//! - [`jni_api`]: the three JNI entry points

pub mod approval;
pub mod crypto;
pub mod engine;
pub mod http;
pub mod jni_api;
pub mod notify;
pub mod prefs;
pub mod push;
pub mod share;
pub mod sse;
pub mod trust;
pub mod updater;
pub mod util;

pub use engine::{Clock, Config, Engine, Host, NoHost};

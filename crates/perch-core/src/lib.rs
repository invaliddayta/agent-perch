//! Core Agent Perch library: paths, atomic persistence, settings, inbox/receipts,
//! process/tmux/systemd/launch/dead/tidy, reviews & feedback, remote nodes, telemetry,
//! recovery, adopt, and install.

pub mod adopt;
pub mod background;
pub mod dead;
pub mod fs_util;
pub mod identity;
pub mod install;
pub mod jobd;
pub mod launch;
pub mod node;
pub mod paths;
pub mod recovery;
pub mod remote;
pub mod review_feedback;
pub mod reviews;
pub mod schedule;
pub mod scopes;
pub mod stall;
pub mod store;
pub mod telemetry;
pub mod tidy;
pub mod tmux;
pub mod uploads;
pub mod workspace;

pub use paths::{home, Paths};

/// A `&'static Regex` compiled once, on first use (callers depend on `regex`).
#[macro_export]
macro_rules! re {
    ($pat:literal) => {{
        static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        RE.get_or_init(|| regex::Regex::new($pat).unwrap())
    }};
}
pub use perch_types::*;

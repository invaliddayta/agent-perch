//! Provider-reported subscription allowances and their resets.

pub mod fmt;
pub mod parse;
pub mod service;

pub use fmt::{level, reset_text};
pub use parse::{parse_chatgpt_at, parse_claude, parse_mistral, reset_timestamp, ParsedUsage};
pub use perch_types::{Subscription, UsageDetail, UsageWindow};
pub use service::{
    ClockFn, UsageConfig, UsageService, DEFAULT_TIMEOUT_MS, FORCE_MIN_MS, FRESH_MS,
    MISTRAL_VIBE_EXPIRES_MS,
};

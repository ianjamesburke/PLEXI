//! Wall-clock readings. One place that spells
//! `SystemTime::now().duration_since(UNIX_EPOCH)`.
//!
//! **Error posture, decided once here:** a clock reading before the Unix
//! epoch is not a recoverable condition any caller can do anything about, and
//! every previous call site already collapsed it to zero (`unwrap_or(0)`,
//! `unwrap_or_default()`, or a bare `unwrap()`). These functions return `0`
//! for a pre-epoch clock rather than making thirty callers restate that.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    since_epoch().as_secs()
}


fn since_epoch() -> std::time::Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

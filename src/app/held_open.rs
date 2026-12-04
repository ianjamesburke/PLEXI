//! A plugin's first open, held until a person answers its load ask.

use std::time::Duration;

/// How long the host holds an open on a person's answer before ending it.
pub(crate) const HELD_OPEN_TIMEOUT: Duration = Duration::from_secs(120);

//! Summary lines contributed by code outside this crate.
//!
//! The periodic log (`copystat`, every ~5 s) calls [`log`], which runs the function registered with [`register`] (one
//! slot: the title-specific replacements in `victory-rhi` register theirs when they are installed). With nothing
//! registered it does nothing. The registered function writes its own `tracing` lines.

use std::sync::OnceLock;

static SUMMARY: OnceLock<fn()> = OnceLock::new();

/// Registers the function that writes extra summary lines. Only the first registration counts.
pub fn register(summary: fn()) {
    let _ = SUMMARY.set(summary);
}

/// Runs the registered summary function, if any (called by the periodic log).
pub(crate) fn log() {
    if let Some(f) = SUMMARY.get() {
        f();
    }
}

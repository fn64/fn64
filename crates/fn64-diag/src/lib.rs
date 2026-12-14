//! Opt-in diagnostic census shared by fn64 probes: one arm gate, one record.
//!
//! Probes call [`arm`] before boot and write [`snapshot_json`] next to their
//! run record. Unarmed, every recording call is one relaxed atomic load and
//! returns. Kinds:
//!
//! - [`timing`]: per-emulated-second event rates checked against
//!   `docs/timing-invariants.toml` (`docs/TIMING-FIDELITY.md`).
//!
//! The record's `entries` array is reserved for keyed counters
//! `(Kind, id, detail, Tag)`. No kind populates it yet.

use std::sync::atomic::{AtomicBool, Ordering};

pub mod timing;

pub const SCHEMA: &str = "fn64.diag-census.v1";

static ARMED: AtomicBool = AtomicBool::new(false);

/// Arm every census kind. Idempotent; never clears what was counted.
pub fn arm() {
    ARMED.store(true, Ordering::Relaxed);
}

/// Stop recording; what was counted stays readable.
pub fn disarm() {
    ARMED.store(false, Ordering::Relaxed);
}

/// Disarm, then drop everything every kind has counted.
pub fn reset() {
    disarm();
    timing::reset_for_session();
}

#[inline(always)]
pub fn armed() -> bool {
    ARMED.load(Ordering::Relaxed)
}

/// The whole census as one JSON document. A kind whose state is locked by
/// the calling thread (a panic hook firing mid-update) is written as `null`
/// instead of deadlocking.
pub fn snapshot_json() -> String {
    let timing = timing::report_json().unwrap_or_else(|| "null".to_string());
    format!(r#"{{"schema":"{SCHEMA}","armed":{},"entries":[],"timing":{timing}}}"#, armed())
}

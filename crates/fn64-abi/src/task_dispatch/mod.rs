//! RSP/RDP task dispatch: microcode admission, interpreter phase management,
//! RDRAM commit, DPC transactions, audio/render backend wiring, and task
//! lifecycle. Split into concern submodules; items are re-exported here so
//! `crate::task_dispatch::X` and cross-submodule `use super::*` both resolve.
//!
//! # Raw-DPC retirement: one deterministic deadline
//!
//! A graphics task's raw-DPC batch runs on the `fn64-rdp` worker while guest
//! time continues. Its guest-visible completion never depends on when that
//! worker finishes:
//!
//! 1. Right after the task's SP completion is scheduled,
//!    [`schedule_raw_dpc_task_batch`] hands the batch to the device fabric.
//!    Command fetch completes at once (DMA_BUSY clears, CURRENT = END), so
//!    an RSP boot -- audio included -- never waits on graphics; a fence still
//!    set at `osSpTaskStartGo_recomp` is a loud trap. The fabric schedules a
//!    `DpcRetire` event at `now + clamp(estimate, sp + 1, vi_field)`, where
//!    the estimate is the cost under [`rdp_retirement_policy`]
//!    (compatibility policy, not silicon timing), and returns a move-only
//!    `DpcRetirementTicket`. [`rdp_cost_shadow`] can record the work-based
//!    cost beside the live one; it never sets a deadline. A yield request can
//!    end the SP task sooner (`SpYieldResponse`). The retirement stays.
//! 2. The batch is joined (blocking) and its ticket redeemed only when
//!    that deadline is the next scheduler boundary (`RdpDeadline`), or when a
//!    later graphics task starts (`LaterGraphics`, which first pulls the
//!    retirement in to `now + 1`). Reaching the deadline unredeemed is a
//!    `DeviceFault::DpcRetirementUnjoined` trap.
//! 3. A VI edge before the deadline does not join. RDRAM holds every
//!    completed field, including the front buffer a double-buffered guest
//!    just swapped to, so `present_render_backend` scans it out through the
//!    backend's `ConcurrentViPresenter`, whose committed state only
//!    publication and presentation on this thread change
//!    ([`concurrent_vi_presentations`] counts these retraces). A backend
//!    without one keeps the host's previous field
//!    ([`audio_priority_vi_join_skips`]).
//!
//! There is no wall-clock budget anywhere on this path. The forced
//! interleavings live in `tests::raw_dpc_session_integration::{xbus_fetch_fence,
//! audio_priority_join}`.

use super::*;
use sha2::{Digest, Sha256};
use std::num::NonZeroU64;

mod lifecycle;
pub(crate) mod rdp_cost_shadow;
pub(crate) mod rdp_work;
pub use rdp_work::rdp_retirement_policy;
pub mod render_join_census;
mod rsp_commit;
mod rsp_lineage;
mod rsp_phase;
mod setup;
mod sp_halt;

pub use lifecycle::*;
pub use rsp_commit::*;
pub use rsp_lineage::*;
pub use rsp_phase::*;
pub(crate) use setup::*;
pub(crate) use sp_halt::*;

#[cfg(feature = "field-costs")]
pub fn pump_stages_timed() -> bool {
    time_pump_stages()
}

#[cfg(any(test, feature = "render-test-support"))]
#[path = "tests/render.rs"]
mod render_fixtures;
#[cfg(test)]
use render_fixtures::{install_running_task_lineage, prepare_renderer_rdram};
#[cfg(feature = "render-test-support")]
#[doc(hidden)]
pub use render_fixtures::raw_dpc_session_integration;

#[cfg(test)]
mod tests;

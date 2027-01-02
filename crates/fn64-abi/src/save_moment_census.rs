//! Off-by-default R3 clean-save-moment census diagnostic.
//!
//! Implements the capture-cut ledger, pure side-effect-free `quiet(park)`
//! bitset predicate, and dual-command (SAVE + live LOAD/Undo) comparison
//! harness specified in the R3 save-format design spec (§§3.2–3.4, §4):
//!
//! - **Off by default (`FN64_SAVE_MOMENT_CENSUS=1` or programmatic arming):**
//!   when off, every hook returns after a relaxed load / cell check and emits
//!   nothing.
//! - **Zero guest-state perturbation:** observes only through pure,
//!   side-effect-free peeks (never settles flash, never invokes MMIO reads with
//!   side effects such as `SP_SEMAPHORE`, never calls `save_renderer_state`,
//!   never calls `apply`, never alters clocks or scheduling).
//! - **Three-rule comparison:** evaluates (a) today's save/load blocker rule
//!   (plus late post-blocker capture failure checks), (b) the R3 quiet
//!   predicate at any external park, and (c) the R3 quiet predicate at a
//!   qualifying presented-frame capture cut (K1–K5), recording overshoot
//!   `delta = final_target - vi_instant` and exact `delta == 0` hits.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;
use std::time::Instant;

use fn64_render::RendererSaveCoherenceSnapshot;
use fn64_runtime::{FabricQuietSnapshot, SpHaltWait};

use crate::{with_executor, with_host};

/// Default opportunity ceiling matching the first CoS escalation trigger
/// (600 consecutive VI opportunities without a qualifying cut).
pub const COS_TRIGGER_CONSECUTIVE_VI_LIMIT: u64 = 600;
/// Second CoS escalation trigger: p99 wait > 60 VI opportunities.
pub const COS_TRIGGER_P99_VI_LIMIT: u64 = 60;

fn env_flag(name: &'static str) -> bool {
    crate::diag_env::diag_env(name).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn env_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| env_flag("FN64_SAVE_MOMENT_CENSUS"))
}

thread_local! {
    static PROGRAMMATIC_ENABLED: Cell<bool> = const { Cell::new(false) };
    static CENSUS: RefCell<CensusState> = RefCell::new(CensusState::new());
    // A single edge, independent of the opt-in diagnostic ledger. An edge
    // expires on the very next dispatch, even when guest time didn't move.
    static EDGE: Cell<Option<FieldEdge>> = const { Cell::new(None) };
    static FIELDS: Cell<u64> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct FieldEdge {
    instant: u64,
    outcome: PresentationOutcome,
    walk_epoch: Option<u64>,
    park: Option<(ParkKind, u64, bool)>,
}

/// Includes crossed, skipped and blank fields. Restoring a state cannot
/// rewind this host-side counter and extend an outstanding request.
pub fn field_ordinal() -> u64 {
    FIELDS.get()
}

#[cfg(feature = "recomp-rs")]
pub(crate) fn current_park() -> ParkAssessment {
    let edge = EDGE.get();
    let (kind, target, short) = edge.and_then(|e| e.park).unwrap_or((
        ParkKind::AdvanceVirtualTime,
        crate::sim_time(),
        true,
    ));
    let dispatched = edge.is_none_or(|e| {
        e.walk_epoch != Some(with_executor(|exec| exec.quiet_snapshot().resume_epoch))
    });
    evaluate_park_pure(
        kind,
        target,
        short,
        0,
        edge.map(|e| (field_ordinal(), e.instant, 0, e.outcome)),
        0,
        false,
        dispatched,
    )
}

/// Returns `true` when the census is armed via `FN64_SAVE_MOMENT_CENSUS=1` or
/// programmatically on the current emulation thread.
#[inline]
pub fn is_enabled() -> bool {
    PROGRAMMATIC_ENABLED.with(Cell::get) || env_enabled()
}

/// Arm or disarm the census programmatically on the current thread. Enabling
/// resets the thread-local census ledger to a clean initial state.
pub fn set_enabled(enabled: bool) {
    PROGRAMMATIC_ENABLED.with(|flag| flag.set(enabled));
    CENSUS.with(|cell| {
        *cell.borrow_mut() = CensusState::new();
    });
}

/// Reset census state for a fresh session on this thread.
pub(crate) fn reset_for_session() {
    EDGE.set(None);
    FIELDS.set(0);
    if !is_enabled() {
        return;
    }
    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        let next_gen = state.timeline_generation.wrapping_add(1).max(1);
        *state = CensusState::new();
        state.timeline_generation = next_gen;
    });
}

/// Advance the timeline generation counter whenever a state install replaces
/// the live machine (R3 §3.2: instants repeat across timelines).
pub fn bump_timeline_generation() {
    EDGE.set(None);
    if !is_enabled() {
        return;
    }
    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.timeline_generation = state.timeline_generation.wrapping_add(1).max(1);
        state.step_opportunities.clear();
        state.last_opportunity_for_presentation = None;
    });
}

/// Presentation outcome recorded on the emulation side inside
/// `present_render_backend`, before any shell/test consumer drains the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PresentationOutcome {
    CommittedSourceField,
    CommittedPostViField,
    CommittedBlankField,
    CompletedFallback,
    SkippedJoin,
    UnsupportedOnly,
    NoBackend,
    NotRecorded,
}

impl PresentationOutcome {
    /// R3 §3.2 K4: qualifying outcomes are a committed source field or post-VI
    /// field, a completed fallback for this opportunity, or an explicitly
    /// committed blank field.
    pub const fn qualifies(self) -> bool {
        matches!(
            self,
            Self::CommittedSourceField
                | Self::CommittedPostViField
                | Self::CommittedBlankField
                | Self::CompletedFallback
        )
    }
}

/// Which external host entry point produced this park.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkKind {
    RunOneStep { stepped: bool },
    AdvanceVirtualTime,
    ResumeHeldController,
}

/// Eligibility failure bitset (R3 §3.4: fails immediately as "cannot be saved",
/// never waits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EligibilityFlags(u32);

impl EligibilityFlags {
    pub const NONE: Self = Self(0);
    pub const NOT_GUEST_KERNEL: Self = Self(1 << 0);
    pub const GUEST_CRASHED: Self = Self(1 << 1);
    pub const THREAD_NOT_SOLE_RUNNABLE: Self = Self(1 << 2);
    pub const HOST_OWNED_OBJECTS: Self = Self(1 << 3);
    pub const UNSUPPORTED_PERIPHERAL: Self = Self(1 << 4);
    pub const NETPLAY_AUTHORITATIVE: Self = Self(1 << 5);
    pub const NON_8MIB_RDRAM: Self = Self(1 << 6);
    pub const DIAGNOSTICS_FORENSICS_ARMED: Self = Self(1 << 7);
    pub const UNSUPPORTED_LANE: Self = Self(1 << 8);
    pub const WASM_EXTENSION_ACTIVE: Self = Self(1 << 9);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn names(self) -> Vec<&'static str> {
        const ALL: [(EligibilityFlags, &str); 10] = [
            (EligibilityFlags::NOT_GUEST_KERNEL, "elig.not_guest_kernel"),
            (EligibilityFlags::GUEST_CRASHED, "elig.guest_crashed"),
            (
                EligibilityFlags::THREAD_NOT_SOLE_RUNNABLE,
                "elig.thread_not_sole_runnable",
            ),
            (
                EligibilityFlags::HOST_OWNED_OBJECTS,
                "elig.host_owned_objects",
            ),
            (
                EligibilityFlags::UNSUPPORTED_PERIPHERAL,
                "elig.unsupported_peripheral",
            ),
            (
                EligibilityFlags::NETPLAY_AUTHORITATIVE,
                "elig.netplay_authoritative",
            ),
            (EligibilityFlags::NON_8MIB_RDRAM, "elig.non_8mib_rdram"),
            (
                EligibilityFlags::DIAGNOSTICS_FORENSICS_ARMED,
                "elig.diagnostics_forensics",
            ),
            (EligibilityFlags::UNSUPPORTED_LANE, "elig.unsupported_lane"),
            (
                EligibilityFlags::WASM_EXTENSION_ACTIVE,
                "elig.wasm_extension_active",
            ),
        ];
        ALL.into_iter()
            .filter_map(|(flag, name)| self.contains(flag).then_some(name))
            .collect()
    }
}

/// Capture-cut failure bitset (R3 §3.2 K1–K5 plus VI off).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CutFlags(u32);

impl CutFlags {
    pub const NONE: Self = Self(0);
    pub const VI_OFF: Self = Self(1 << 0);
    pub const NO_OPPORTUNITY_IN_STEP: Self = Self(1 << 1);
    pub const CLOCK_NOT_SETTLED: Self = Self(1 << 2);
    pub const GUEST_DISPATCHED_AFTER_WALK: Self = Self(1 << 3);
    pub const PRESENTATION_NOT_QUALIFYING: Self = Self(1 << 4);
    pub const OPPORTUNITY_ALREADY_USED: Self = Self(1 << 5);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn names(self) -> Vec<&'static str> {
        const ALL: [(CutFlags, &str); 6] = [
            (CutFlags::VI_OFF, "cut.vi_off"),
            (CutFlags::NO_OPPORTUNITY_IN_STEP, "cut.no_opportunity"),
            (CutFlags::CLOCK_NOT_SETTLED, "cut.k2_clock_not_settled"),
            (
                CutFlags::GUEST_DISPATCHED_AFTER_WALK,
                "cut.k3_guest_dispatched",
            ),
            (
                CutFlags::PRESENTATION_NOT_QUALIFYING,
                "cut.k4_presentation_not_qualifying",
            ),
            (
                CutFlags::OPPORTUNITY_ALREADY_USED,
                "cut.k5_opportunity_reused",
            ),
        ];
        ALL.into_iter()
            .filter_map(|(flag, name)| self.contains(flag).then_some(name))
            .collect()
    }
}

/// R3 §3.4 quiet-predicate bitset. `Q_HOST` is split into
/// `Q_HOST_INTR_OR_PUB` (host interrupt routes, worker busy, unpublished
/// completions, raw batches, fill publications) and `Q_HOST_GPU_TARGETS`
/// (unresolved stale/dirty GPU color or Z targets) so the census reports the
/// exact cost of unresolved GPU targets on its own line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct QuietFlags(u32);

impl QuietFlags {
    pub const NONE: Self = Self(0);
    pub const Q_CLOCK: Self = Self(1 << 0);
    pub const Q_CPU: Self = Self(1 << 1);
    pub const Q_SP: Self = Self(1 << 2);
    pub const Q_DP: Self = Self(1 << 3);
    pub const Q_PI: Self = Self(1 << 4);
    pub const Q_SI: Self = Self(1 << 5);
    pub const Q_SAVE: Self = Self(1 << 6);
    pub const Q_EV: Self = Self(1 << 7);
    pub const Q_HOST_INTR_OR_PUB: Self = Self(1 << 8);
    pub const Q_HOST_GPU_TARGETS: Self = Self(1 << 9);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Returns this bitset with `Q_HOST_GPU_TARGETS` masked out, isolating
    /// every other quiet term from unresolved GPU residency.
    pub const fn without_gpu_targets(self) -> Self {
        Self(self.0 & !Self::Q_HOST_GPU_TARGETS.0)
    }

    pub const fn count(self) -> u32 {
        self.0.count_ones()
    }

    pub fn names(self) -> Vec<&'static str> {
        const ALL: [(QuietFlags, &str); 10] = [
            (QuietFlags::Q_CLOCK, "Q-CLOCK"),
            (QuietFlags::Q_CPU, "Q-CPU"),
            (QuietFlags::Q_SP, "Q-SP"),
            (QuietFlags::Q_DP, "Q-DP"),
            (QuietFlags::Q_PI, "Q-PI"),
            (QuietFlags::Q_SI, "Q-SI"),
            (QuietFlags::Q_SAVE, "Q-SAVE"),
            (QuietFlags::Q_EV, "Q-EV"),
            (QuietFlags::Q_HOST_INTR_OR_PUB, "Q-HOST(intr/pub)"),
            (QuietFlags::Q_HOST_GPU_TARGETS, "Q-HOST(gpu-targets)"),
        ];
        ALL.into_iter()
            .filter_map(|(flag, name)| self.contains(flag).then_some(name))
            .collect()
    }
}

/// Detailed per-park diagnostic fields matching R3 §4.2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParkDetail {
    pub step_index: u64,
    pub park_kind: ParkKind,
    pub sim_time: u64,
    pub fabric_now: u64,
    pub final_target: u64,
    pub sp_halt_wait: SpHaltWait,
    pub lle_poll_wait: Option<&'static str>,
    pub rsp_interpreter: &'static str,
    pub rsp_interpreter_unsavable: bool,
    pub dpc_start: u32,
    pub dpc_current: u32,
    pub dpc_end: u32,
    pub dpc_frozen: bool,
    pub dpc_start_valid: bool,
    pub dpc_stalled: bool,
    pub dpc_discarded_tail: bool,
    pub dpc_retirements_total: usize,
    pub dpc_retirements_redeemed: usize,
    pub dpc_publications_total: usize,
    pub dpc_publications_redeemed: usize,
    pub dpc_async_batch_pending: bool,
    pub dpc_hle_continuation_pending: bool,
    pub flash_pending_raw: bool,
    pub flash_cycles_to_ready: Option<u64>,
    pub flash_would_settle_projected: bool,
    pub eeprom_pending: bool,
    pub renderer_present: bool,
    pub renderer_worker_busy: bool,
    pub renderer_coherence: RendererSaveCoherenceSnapshot,
    pub today_save_blocker: Option<&'static str>,
    pub today_load_blocker: Option<&'static str>,
    pub today_late_capture_failure: Option<&'static str>,
}

/// Full pure evaluation of one external park.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParkAssessment {
    pub eligibility: EligibilityFlags,
    pub cut: CutFlags,
    pub quiet_raw: QuietFlags,
    pub quiet_projected: QuietFlags,
    pub opportunity_ordinal: Option<u64>,
    pub opportunity_instant: Option<u64>,
    pub presentation_outcome: Option<PresentationOutcome>,
    pub overshoot_delta: Option<u64>,
    pub detail: ParkDetail,
}

impl ParkAssessment {
    /// True under rule (a) today's save blocker + actual capture preconditions.
    pub const fn passes_today_save(&self) -> bool {
        self.detail.today_save_blocker.is_none()
            && self.detail.today_late_capture_failure.is_none()
    }

    /// True under rule (a) today's load blocker + actual capture/restore preconditions.
    pub const fn passes_today_load(&self) -> bool {
        self.detail.today_load_blocker.is_none()
            && self.detail.today_late_capture_failure.is_none()
    }

    /// True under rule (b) strict quiet at any external park (raw flash).
    pub const fn passes_quiet_any_park_strict_raw(&self) -> bool {
        self.eligibility.is_empty() && self.quiet_raw.is_empty()
    }

    /// True under rule (b) quiet at any external park excluding unresolved GPU
    /// targets (raw flash).
    pub const fn passes_quiet_any_park_no_gpu_raw(&self) -> bool {
        self.eligibility.is_empty() && self.quiet_raw.without_gpu_targets().is_empty()
    }

    /// True under rule (b) quiet at any external park excluding unresolved GPU
    /// targets, with projected R3 §3.3 flash settle.
    pub const fn passes_quiet_any_park_no_gpu_projected(&self) -> bool {
        self.eligibility.is_empty() && self.quiet_projected.without_gpu_targets().is_empty()
    }

    /// True under rule (c) strict quiet at qualifying capture cut (raw flash).
    pub const fn passes_cut_strict_raw(&self) -> bool {
        self.eligibility.is_empty() && self.cut.is_empty() && self.quiet_raw.is_empty()
    }

    /// True under rule (c) quiet at qualifying capture cut excluding unresolved
    /// GPU targets (raw flash).
    pub const fn passes_cut_no_gpu_raw(&self) -> bool {
        self.eligibility.is_empty()
            && self.cut.is_empty()
            && self.quiet_raw.without_gpu_targets().is_empty()
    }

    /// True under rule (c) strict quiet at qualifying capture cut with
    /// projected R3 §3.3 flash settle.
    pub const fn passes_cut_strict_projected(&self) -> bool {
        self.eligibility.is_empty() && self.cut.is_empty() && self.quiet_projected.is_empty()
    }

    /// True under rule (c) quiet at qualifying capture cut excluding unresolved
    /// GPU targets, with projected R3 §3.3 flash settle.
    pub const fn passes_cut_no_gpu_projected(&self) -> bool {
        self.eligibility.is_empty()
            && self.cut.is_empty()
            && self.quiet_projected.without_gpu_targets().is_empty()
    }
}

/// Logged record for every VI opportunity (R3 §4.1, §4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpportunityRecord {
    pub ordinal: u64,
    pub instant: u64,
    pub timeline_generation: u64,
    pub outcome: PresentationOutcome,
    pub followed_by_park: bool,
    pub crossed_with_others: bool,
    pub overshoot_delta: Option<u64>,
    pub accepted_strict_raw: bool,
    pub accepted_no_gpu_raw: bool,
    pub accepted_strict_projected: bool,
    pub accepted_no_gpu_projected: bool,
}

/// Which player/session command a wait probe models (R3 §4.3: SAVE and live
/// LOAD/Undo are measured separately).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandKind {
    Save,
    LiveLoadUndo,
}

/// Terminal disposition of one rule's wait for a command probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandWaitOutcome {
    CutReached,
    OpportunityLimit,
    ViOff,
    Unsupported,
    CensoredTraceEnd,
}

/// Measured wait for a single rule on one command probe.
#[derive(Clone, Debug, PartialEq)]
pub struct RuleWaitSample {
    pub outcome: CommandWaitOutcome,
    pub steps_waited: u64,
    pub cycles_waited: u64,
    pub vi_opportunities_waited: u64,
    pub wall_ms_waited: f64,
    pub overshoot_delta: Option<u64>,
    pub exact_hit: bool,
}

/// One scripted or live command probe comparing all three rules simultaneously
/// on the same unperturbed timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandProbeRecord {
    pub id: u64,
    pub kind: CommandKind,
    pub request_cycle: u64,
    pub request_vi_ordinal: u64,
    pub today: RuleWaitSample,
    pub quiet_any_strict_raw: RuleWaitSample,
    pub quiet_any_no_gpu_raw: RuleWaitSample,
    pub quiet_cut_strict_raw: RuleWaitSample,
    pub quiet_cut_no_gpu_raw: RuleWaitSample,
    pub quiet_cut_no_gpu_projected: RuleWaitSample,
}

/// Summary distribution over a slice of integer samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IntDistribution {
    pub count: usize,
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
    pub max: u64,
}

impl IntDistribution {
    pub fn from_samples(mut samples: Vec<u64>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_unstable();
        let n = samples.len();
        let idx = |pct: usize| -> usize { ((n - 1) * pct) / 100 };
        Self {
            count: n,
            p50: samples[idx(50)],
            p95: samples[idx(95)],
            p99: samples[idx(99)],
            max: samples[n - 1],
        }
    }
}

/// Summary distribution over floating-point wall-time millisecond samples.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FloatDistribution {
    pub count: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl FloatDistribution {
    pub fn from_samples(mut samples: Vec<f64>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_by(|a, b| a.total_cmp(b));
        let n = samples.len();
        let idx = |pct: usize| -> usize { ((n - 1) * pct) / 100 };
        Self {
            count: n,
            p50: samples[idx(50)],
            p95: samples[idx(95)],
            p99: samples[idx(99)],
            max: samples[n - 1],
        }
    }
}

/// Explicit evaluation of the three adopted CoS escalation triggers (R3 §4.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CosEscalationTriggers {
    /// Trigger 1: zero qualifying cuts across 600 consecutive VI opportunities.
    pub no_cut_in_600_vi: bool,
    /// Trigger 2: 99th-percentile wait > 60 VI opportunities (save or live load).
    pub p99_wait_over_60_vi: bool,
    /// Trigger 3: demonstrated permanent unavailability (non-zero opportunities
    /// with zero qualifying cuts across the run, or any unsupported/permanent
    /// block).
    pub permanent_block: bool,
}

impl CosEscalationTriggers {
    pub const fn any_fired(self) -> bool {
        self.no_cut_in_600_vi || self.p99_wait_over_60_vi || self.permanent_block
    }
}

/// Aggregate census report across a session or test trace (R3 §4.4).
#[derive(Clone, Debug)]
pub struct CensusSummary {
    pub timeline_generation: u64,
    pub parks_total: u64,
    pub opportunities_total: u64,
    pub opportunities_qualifying_present: u64,
    pub opportunities_crossed_missed: u64,
    pub opportunities_without_park: u64,
    pub opportunities_skipped_join: u64,
    pub opportunities_unsupported_present: u64,
    pub opportunities_blank: u64,
    pub opportunities_fallback: u64,
    pub cuts_strict_raw: u64,
    pub cuts_no_gpu_raw: u64,
    pub cuts_strict_projected: u64,
    pub cuts_no_gpu_projected: u64,
    pub exact_hits_delta_zero_all_vi_parks: u64,
    pub exact_hits_delta_zero_strict_cuts: u64,
    pub exact_hits_delta_zero_no_gpu_cuts: u64,
    pub overshoot_delta: IntDistribution,
    pub max_consecutive_vi_without_cut_strict_raw: u64,
    pub max_consecutive_vi_without_cut_no_gpu_raw: u64,
    pub max_consecutive_vi_without_cut_no_gpu_projected: u64,
    pub sole_cause_vi_parks_raw: BTreeMap<&'static str, u64>,
    pub joint_cause_vi_parks_raw: BTreeMap<String, u64>,
    pub sole_cause_all_parks_raw: BTreeMap<&'static str, u64>,
    pub dpc_discarded_tail_parks: u64,
    pub rsp_missing_image_parks: u64,
    pub unresolved_gpu_target_vi_parks: u64,
    pub flash_matured_unsettled_parks: u64,
    pub today_blocker_late_fail_parks: u64,
    pub command_probes: Vec<CommandProbeRecord>,
    pub triggers_strict_raw: CosEscalationTriggers,
    pub triggers_no_gpu_raw: CosEscalationTriggers,
    pub triggers_no_gpu_projected: CosEscalationTriggers,
}

/// Per-rule K5 already-used state for a single VI opportunity ordinal.
#[derive(Clone, Copy, Debug, Default)]
struct CutAlreadyUsed {
    strict_raw: bool,
    no_gpu_raw: bool,
    no_gpu_projected: bool,
}

#[derive(Clone, Debug)]
struct ActiveCommandProbe {
    id: u64,
    kind: CommandKind,
    opportunity_limit: u64,
    request_step: u64,
    request_cycle: u64,
    request_vi_ordinal: u64,
    request_wall: Instant,
    today: Option<RuleWaitSample>,
    quiet_any_strict_raw: Option<RuleWaitSample>,
    quiet_any_no_gpu_raw: Option<RuleWaitSample>,
    quiet_cut_strict_raw: Option<RuleWaitSample>,
    quiet_cut_no_gpu_raw: Option<RuleWaitSample>,
    quiet_cut_no_gpu_projected: Option<RuleWaitSample>,
}

impl ActiveCommandProbe {
    fn all_resolved(&self) -> bool {
        self.today.is_some()
            && self.quiet_any_strict_raw.is_some()
            && self.quiet_any_no_gpu_raw.is_some()
            && self.quiet_cut_strict_raw.is_some()
            && self.quiet_cut_no_gpu_raw.is_some()
            && self.quiet_cut_no_gpu_projected.is_some()
    }

    fn make_sample(
        &self,
        outcome: CommandWaitOutcome,
        step_index: u64,
        sim_time: u64,
        vi_ordinal: u64,
        overshoot_delta: Option<u64>,
    ) -> RuleWaitSample {
        RuleWaitSample {
            outcome,
            steps_waited: step_index.saturating_sub(self.request_step),
            cycles_waited: sim_time.saturating_sub(self.request_cycle),
            vi_opportunities_waited: vi_ordinal.saturating_sub(self.request_vi_ordinal),
            wall_ms_waited: self.request_wall.elapsed().as_secs_f64() * 1000.0,
            overshoot_delta,
            exact_hit: overshoot_delta == Some(0),
        }
    }

    fn observe_park(
        &mut self,
        assessment: &ParkAssessment,
        current_vi_ordinal: u64,
        already_used: CutAlreadyUsed,
    ) {
        let step = assessment.detail.step_index;
        let sim_time = assessment.detail.sim_time;
        let vi_waited = current_vi_ordinal.saturating_sub(self.request_vi_ordinal);
        let unsupported = !assessment.eligibility.is_empty();
        let vi_off = assessment.cut.contains(CutFlags::VI_OFF);
        let over_limit = vi_waited >= self.opportunity_limit;

        if self.today.is_none() {
            let passed = match self.kind {
                CommandKind::Save => assessment.passes_today_save(),
                CommandKind::LiveLoadUndo => assessment.passes_today_load(),
            };
            if passed {
                self.today = Some(self.make_sample(
                    CommandWaitOutcome::CutReached,
                    step,
                    sim_time,
                    current_vi_ordinal,
                    assessment.overshoot_delta,
                ));
            } else if unsupported {
                self.today = Some(self.make_sample(
                    CommandWaitOutcome::Unsupported,
                    step,
                    sim_time,
                    current_vi_ordinal,
                    None,
                ));
            } else if over_limit {
                self.today = Some(self.make_sample(
                    CommandWaitOutcome::OpportunityLimit,
                    step,
                    sim_time,
                    current_vi_ordinal,
                    None,
                ));
            }
        }

        let req_step = self.request_step;
        let req_cycle = self.request_cycle;
        let req_vi = self.request_vi_ordinal;
        let req_wall = self.request_wall;
        let make = |outcome: CommandWaitOutcome, delta: Option<u64>| RuleWaitSample {
            outcome,
            steps_waited: step.saturating_sub(req_step),
            cycles_waited: sim_time.saturating_sub(req_cycle),
            vi_opportunities_waited: current_vi_ordinal.saturating_sub(req_vi),
            wall_ms_waited: req_wall.elapsed().as_secs_f64() * 1000.0,
            overshoot_delta: delta,
            exact_hit: delta == Some(0),
        };

        let update_rule = |slot: &mut Option<RuleWaitSample>,
                           passed: bool,
                           needs_cut: bool,
                           delta: Option<u64>| {
            if slot.is_some() {
                return;
            }
            if unsupported {
                *slot = Some(make(CommandWaitOutcome::Unsupported, None));
            } else if needs_cut && vi_off {
                *slot = Some(make(CommandWaitOutcome::ViOff, None));
            } else if passed {
                *slot = Some(make(CommandWaitOutcome::CutReached, delta));
            } else if over_limit {
                *slot = Some(make(CommandWaitOutcome::OpportunityLimit, None));
            }
        };

        update_rule(
            &mut self.quiet_any_strict_raw,
            assessment.passes_quiet_any_park_strict_raw(),
            false,
            assessment.overshoot_delta,
        );
        update_rule(
            &mut self.quiet_any_no_gpu_raw,
            assessment.passes_quiet_any_park_no_gpu_raw(),
            false,
            assessment.overshoot_delta,
        );
        update_rule(
            &mut self.quiet_cut_strict_raw,
            !already_used.strict_raw && assessment.passes_cut_strict_raw(),
            true,
            assessment.overshoot_delta,
        );
        update_rule(
            &mut self.quiet_cut_no_gpu_raw,
            !already_used.no_gpu_raw && assessment.passes_cut_no_gpu_raw(),
            true,
            assessment.overshoot_delta,
        );
        update_rule(
            &mut self.quiet_cut_no_gpu_projected,
            !already_used.no_gpu_projected && assessment.passes_cut_no_gpu_projected(),
            true,
            assessment.overshoot_delta,
        );
    }

    fn finish(self, step_index: u64, sim_time: u64, vi_ordinal: u64) -> CommandProbeRecord {
        let fallback_sample = self.make_sample(
            CommandWaitOutcome::CensoredTraceEnd,
            step_index,
            sim_time,
            vi_ordinal,
            None,
        );
        let Self {
            id,
            kind,
            request_cycle,
            request_vi_ordinal,
            today,
            quiet_any_strict_raw,
            quiet_any_no_gpu_raw,
            quiet_cut_strict_raw,
            quiet_cut_no_gpu_raw,
            quiet_cut_no_gpu_projected,
            ..
        } = self;
        CommandProbeRecord {
            id,
            kind,
            request_cycle,
            request_vi_ordinal,
            today: today.unwrap_or_else(|| fallback_sample.clone()),
            quiet_any_strict_raw: quiet_any_strict_raw.unwrap_or_else(|| fallback_sample.clone()),
            quiet_any_no_gpu_raw: quiet_any_no_gpu_raw.unwrap_or_else(|| fallback_sample.clone()),
            quiet_cut_strict_raw: quiet_cut_strict_raw.unwrap_or_else(|| fallback_sample.clone()),
            quiet_cut_no_gpu_raw: quiet_cut_no_gpu_raw.unwrap_or_else(|| fallback_sample.clone()),
            quiet_cut_no_gpu_projected: quiet_cut_no_gpu_projected.unwrap_or(fallback_sample),
        }
    }
}

struct CensusState {
    timeline_generation: u64,
    next_opportunity_ordinal: u64,
    parks_total: u64,
    /// Opportunities committed inside the currently open step/advance.
    step_opportunities: Vec<usize>,
    /// Index in `opportunities` of the opportunity currently inside
    /// `present_render_backend`.
    last_opportunity_for_presentation: Option<usize>,
    /// Opportunities already consumed by a capture cut (enforces K5: at most
    /// one cut per VI opportunity).
    used_cut_ordinals_strict_raw: HashSet<u64>,
    used_cut_ordinals_no_gpu_raw: HashSet<u64>,
    used_cut_ordinals_strict_projected: HashSet<u64>,
    used_cut_ordinals_no_gpu_projected: HashSet<u64>,
    opportunities: Vec<OpportunityRecord>,
    overshoot_deltas: Vec<u64>,
    exact_hits_delta_zero_all_vi_parks: u64,
    exact_hits_delta_zero_strict_cuts: u64,
    exact_hits_delta_zero_no_gpu_cuts: u64,
    cur_gap_strict_raw: u64,
    max_gap_strict_raw: u64,
    cur_gap_no_gpu_raw: u64,
    max_gap_no_gpu_raw: u64,
    cur_gap_no_gpu_projected: u64,
    max_gap_no_gpu_projected: u64,
    sole_cause_vi_parks_raw: BTreeMap<&'static str, u64>,
    joint_cause_vi_parks_raw: BTreeMap<String, u64>,
    sole_cause_all_parks_raw: BTreeMap<&'static str, u64>,
    dpc_discarded_tail_parks: u64,
    rsp_missing_image_parks: u64,
    unresolved_gpu_target_vi_parks: u64,
    flash_matured_unsettled_parks: u64,
    today_blocker_late_fail_parks: u64,
    next_command_id: u64,
    active_commands: Vec<ActiveCommandProbe>,
    completed_commands: Vec<CommandProbeRecord>,
    last_assessment: Option<ParkAssessment>,
    last_sim_time: u64,
    walk_end_resume_epoch: Option<u64>,
}

impl CensusState {
    fn new() -> Self {
        Self {
            timeline_generation: 1,
            next_opportunity_ordinal: 1,
            parks_total: 0,
            step_opportunities: Vec::new(),
            last_opportunity_for_presentation: None,
            used_cut_ordinals_strict_raw: HashSet::new(),
            used_cut_ordinals_no_gpu_raw: HashSet::new(),
            used_cut_ordinals_strict_projected: HashSet::new(),
            used_cut_ordinals_no_gpu_projected: HashSet::new(),
            opportunities: Vec::new(),
            overshoot_deltas: Vec::new(),
            exact_hits_delta_zero_all_vi_parks: 0,
            exact_hits_delta_zero_strict_cuts: 0,
            exact_hits_delta_zero_no_gpu_cuts: 0,
            cur_gap_strict_raw: 0,
            max_gap_strict_raw: 0,
            cur_gap_no_gpu_raw: 0,
            max_gap_no_gpu_raw: 0,
            cur_gap_no_gpu_projected: 0,
            max_gap_no_gpu_projected: 0,
            sole_cause_vi_parks_raw: BTreeMap::new(),
            joint_cause_vi_parks_raw: BTreeMap::new(),
            sole_cause_all_parks_raw: BTreeMap::new(),
            dpc_discarded_tail_parks: 0,
            rsp_missing_image_parks: 0,
            unresolved_gpu_target_vi_parks: 0,
            flash_matured_unsettled_parks: 0,
            today_blocker_late_fail_parks: 0,
            next_command_id: 1,
            active_commands: Vec::new(),
            completed_commands: Vec::new(),
            last_assessment: None,
            last_sim_time: 0,
            walk_end_resume_epoch: None,
        }
    }
}

/// Begin one external step or idle-advance scope. Clears any opportunities
/// left over from an aborted scope.
#[inline]
pub(crate) fn on_step_or_advance_begin() {
    EDGE.set(None);
    if !is_enabled() {
        return;
    }
    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.step_opportunities.clear();
        state.last_opportunity_for_presentation = None;
        state.walk_end_resume_epoch = None;
    });
}

/// Mark the moment `commit_time_target` finished its walk so K3 can verify
/// that zero guest instructions were dispatched between walk end and park.
#[inline]
pub(crate) fn on_walk_finished() {
    if let Some(mut edge) = EDGE.get() {
        edge.walk_epoch = Some(with_executor(|exec| exec.quiet_snapshot().resume_epoch));
        EDGE.set(Some(edge));
    }
    if !is_enabled() {
        return;
    }
    let epoch = with_executor(|exec| exec.quiet_snapshot().resume_epoch);
    CENSUS.with(|cell| {
        cell.borrow_mut().walk_end_resume_epoch = Some(epoch);
    });
}

/// Record one VI notification (opportunity) before presentation runs.
#[inline]
pub(crate) fn on_vi_opportunity(instant: u64) {
    FIELDS.set(field_ordinal().wrapping_add(1));
    EDGE.set(Some(FieldEdge {
        instant,
        outcome: PresentationOutcome::NotRecorded,
        walk_epoch: None,
        park: None,
    }));
    if !is_enabled() {
        return;
    }
    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        let ordinal = state.next_opportunity_ordinal;
        state.next_opportunity_ordinal = ordinal.saturating_add(1);
        let timeline_generation = state.timeline_generation;
        let idx = state.opportunities.len();
        state.opportunities.push(OpportunityRecord {
            ordinal,
            instant,
            timeline_generation,
            outcome: PresentationOutcome::NotRecorded,
            followed_by_park: false,
            crossed_with_others: false,
            overshoot_delta: None,
            accepted_strict_raw: false,
            accepted_no_gpu_raw: false,
            accepted_strict_projected: false,
            accepted_no_gpu_projected: false,
        });
        state.step_opportunities.push(idx);
        state.last_opportunity_for_presentation = Some(idx);
    });
}

/// Record the presentation outcome inside `present_render_backend` before any
/// consumer drains `PENDING_PRESENTED_*`.
#[inline]
pub(crate) fn on_vi_presentation_outcome(retrace_at: u64, outcome: PresentationOutcome) {
    if let Some(mut edge) = EDGE.get().filter(|edge| edge.instant == retrace_at) {
        edge.outcome = outcome;
        EDGE.set(Some(edge));
    }
    if !is_enabled() {
        return;
    }
    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        let Some(idx) = state.last_opportunity_for_presentation else {
            return;
        };
        if let Some(record) = state.opportunities.get_mut(idx) {
            if record.instant == retrace_at {
                record.outcome = outcome;
            }
        }
    });
}

/// Evaluate the pure R3 quiet predicate and capture-cut criteria at an
/// external park. Performs zero mutations to any guest, device, flash, or
/// renderer state.
pub fn evaluate_park_pure(
    park_kind: ParkKind,
    final_target: u64,
    walk_cut_short: bool,
    step_index: u64,
    last_opp: Option<(u64, u64, u64, PresentationOutcome)>,
    current_timeline_generation: u64,
    opportunity_already_used: bool,
    guest_dispatched_after_walk: bool,
) -> ParkAssessment {
    let exec_snap = with_executor(|exec| exec.quiet_snapshot());
    let (
        fabric,
        rdram_len,
        pending_pi_completions_empty,
        pending_si_completion_none,
        pending_host_interrupt_routes_empty,
        completed_pfs_is_plug_empty,
        rsp_interp_name,
        rsp_interp_quiet,
        rsp_interp_today_savable,
        flash_pending,
    ) = with_host(|host| {
        let fabric = host.device_fabric.quiet_snapshot();
        let (rsp_name, rsp_quiet, rsp_today_savable) =
            match &host.rsp_interpreter_state {
                crate::task_dispatch::RspInterpreterStateEvidenceSnapshot::Reset => {
                    ("Reset", true, true)
                }
                crate::task_dispatch::RspInterpreterStateEvidenceSnapshot::Exact(state) => {
                    let check = state.quiet_image_check();
                    (
                        "Exact",
                        check.is_quiet(),
                        !check.has_dp_submissions && !check.has_rdram_before_images,
                    )
                }
                crate::task_dispatch::RspInterpreterStateEvidenceSnapshot::HleCompatibility(
                    state,
                ) => {
                    let check = state.quiet_image_check();
                    (
                        "HleCompatibility",
                        check.is_quiet(),
                        !check.has_dp_submissions && !check.has_rdram_before_images,
                    )
                }
                crate::task_dispatch::RspInterpreterStateEvidenceSnapshot::HleCompatibilityUnavailable {
                    ..
                } => ("HleCompatibilityUnavailable", false, true),
                crate::task_dispatch::RspInterpreterStateEvidenceSnapshot::InFlight { .. } => {
                    ("InFlight", false, true)
                }
            };
        (
            fabric,
            host.runtime_rdram_len,
            host.pending_pi_completions.is_empty(),
            host.pending_si_completion.is_none(),
            host.pending_host_interrupt_routes.is_empty(),
            host.completed_pfs_is_plug.is_empty(),
            rsp_name,
            rsp_quiet,
            rsp_today_savable,
            host.flash.pending_operation(),
        )
    });

    let lle_poll_wait = crate::task_dispatch::lle_poll_wait_kind_name();
    let due_rsp_wait = crate::task_dispatch::has_due_rsp_wait_at_or_before(fabric.now);
    let dpc_async_batch_pending = crate::task_dispatch::async_lle_render_pending();
    let dpc_hle_continuation_pending =
        crate::task_dispatch::HLE_RENDER_CONTINUATION.with_borrow(Option::is_some);

    let (renderer_present, renderer_worker_busy, renderer_coherence) =
        crate::task_dispatch::RENDER_BACKEND.with_borrow(|backend| match backend.as_ref() {
            None => (false, false, RendererSaveCoherenceSnapshot::default()),
            Some(registered) => match registered.try_save_coherence_snapshot() {
                Some(snap) => (true, false, snap),
                None => (true, true, RendererSaveCoherenceSnapshot::default()),
            },
        });

    let netplay_auth = crate::si::authoritative_controller_input_installed();
    let held_controller_target = crate::si::held_controller_time_target().is_some();
    let extension_active = crate::extension::has_installed_extension();
    #[cfg(feature = "recomp-rs")]
    let extension_busy = crate::extension::save_blocker_reason().is_some();
    #[cfg(not(feature = "recomp-rs"))]
    let extension_busy = false;

    #[cfg(feature = "recomp-rs")]
    let (
        runner_status,
        diagnostics_armed,
        today_save_blocker,
        today_load_blocker,
        lle_poll_today_unsavable,
    ) = {
        let runner_status = crate::save_state::parked_runner_quiet_status();
        let diagnostics_armed = crate::save_state::diagnostics_blocker().is_some();
        let today_save_blocker = crate::save_state::blocker().map(|b| match b {
            fn64_runtime::device::SaveBlocker::Busy(reason)
            | fn64_runtime::device::SaveBlocker::Unsupported(reason) => reason,
        });
        let today_load_blocker = crate::save_state::load_blocker().map(|b| match b {
            fn64_runtime::device::SaveBlocker::Busy(reason)
            | fn64_runtime::device::SaveBlocker::Unsupported(reason) => reason,
        });
        let lle_poll_today_unsavable = crate::task_dispatch::save_lle_poll().is_err();
        (
            runner_status,
            diagnostics_armed,
            today_save_blocker,
            today_load_blocker,
            lle_poll_today_unsavable,
        )
    };
    #[cfg(not(feature = "recomp-rs"))]
    let (
        diagnostics_armed,
        today_save_blocker,
        today_load_blocker,
        lle_poll_today_unsavable,
    ) = (
        false,
        Some("recomp-rs lane not compiled"),
        Some("recomp-rs lane not compiled"),
        false,
    );

    // Late failures that today's `blocker()` misses (R3 §3.1).
    let today_late_capture_failure = if !rsp_interp_today_savable {
        Some("the RSP holds an RDP submission")
    } else if lle_poll_today_unsavable {
        Some("the suspended RSP phase holds an RDP submission")
    } else if renderer_present && (renderer_worker_busy || !renderer_coherence.is_idle_for_save()) {
        Some("an RDP submission is not published yet")
    } else {
        None
    };

    // 1. Eligibility (R3 §3.4).
    let mut eligibility = EligibilityFlags::NONE;
    if !exec_snap.guest_kernel {
        eligibility.insert(EligibilityFlags::NOT_GUEST_KERNEL);
    }
    if !exec_snap.guest_running {
        eligibility.insert(EligibilityFlags::GUEST_CRASHED);
    }
    if !exec_snap.sole_started_runnable_thread {
        eligibility.insert(EligibilityFlags::THREAD_NOT_SOLE_RUNNABLE);
    }
    if !exec_snap.no_host_owned_objects {
        eligibility.insert(EligibilityFlags::HOST_OWNED_OBJECTS);
    }
    if exec_snap.peripherals_blocker.is_some() {
        eligibility.insert(EligibilityFlags::UNSUPPORTED_PERIPHERAL);
    }
    if netplay_auth {
        eligibility.insert(EligibilityFlags::NETPLAY_AUTHORITATIVE);
    }
    if rdram_len != fn64_runtime::rdram::DEFAULT_RDRAM_SIZE {
        eligibility.insert(EligibilityFlags::NON_8MIB_RDRAM);
    }
    if diagnostics_armed {
        eligibility.insert(EligibilityFlags::DIAGNOSTICS_FORENSICS_ARMED);
    }
    if extension_active {
        eligibility.insert(EligibilityFlags::WASM_EXTENSION_ACTIVE);
    }
    #[cfg(not(feature = "recomp-rs"))]
    eligibility.insert(EligibilityFlags::UNSUPPORTED_LANE);

    // 2. Clock / K2 invariant (shared by cut K2 and Q-CLOCK).
    let clock_settled = exec_snap.sim_time == fabric.now
        && fabric.now == final_target
        && !exec_snap.pending_time_target
        && !walk_cut_short
        && !fabric.has_due_event_at_or_before_now
        && !exec_snap.next_timer_due_at_or_before_now
        && !exec_snap.host_kernel_work
        && !due_rsp_wait;

    // 3. Cut criteria K1–K5 (R3 §3.2).
    let mut cut = CutFlags::NONE;
    if !fabric.vi_armed {
        cut.insert(CutFlags::VI_OFF);
    }
    if !clock_settled {
        cut.insert(CutFlags::CLOCK_NOT_SETTLED);
    }
    if guest_dispatched_after_walk {
        cut.insert(CutFlags::GUEST_DISPATCHED_AFTER_WALK);
    }
    let (opportunity_ordinal, opportunity_instant, presentation_outcome, overshoot_delta) =
        match last_opp {
            Some((ordinal, instant, gen, outcome)) => {
                if !outcome.qualifies() || gen != current_timeline_generation {
                    cut.insert(CutFlags::PRESENTATION_NOT_QUALIFYING);
                }
                if opportunity_already_used {
                    cut.insert(CutFlags::OPPORTUNITY_ALREADY_USED);
                }
                (
                    Some(ordinal),
                    Some(instant),
                    Some(outcome),
                    Some(final_target.saturating_sub(instant)),
                )
            }
            None => {
                cut.insert(CutFlags::NO_OPPORTUNITY_IN_STEP);
                (None, None, None, None)
            }
        };

    // 4. Quiet predicate terms (R3 §3.4).
    let mut quiet_raw = QuietFlags::NONE;
    if !clock_settled {
        quiet_raw.insert(QuietFlags::Q_CLOCK);
    }

    #[cfg(feature = "recomp-rs")]
    let runner_cpu_quiet = runner_status.parked
        && (runner_status.exit_checkpoint_or_yield || runner_status.exit_wide_transfer)
        && !runner_status.open_step_active
        && !runner_status.open_step_delay_slot
        && !runner_status.cop0_count_write_pending
        && !runner_status.cop0_compare_write_pending;
    #[cfg(not(feature = "recomp-rs"))]
    let runner_cpu_quiet = false;

    if !runner_cpu_quiet
        || exec_snap.running
        || exec_snap.pending_resume
        || exec_snap.host_kernel_work
        || exec_snap.pending_cp0_write
        || exec_snap.cp0_compare_write_at
        || exec_snap.cp0_count_write_at
        || held_controller_target
        || extension_busy
    {
        quiet_raw.insert(QuietFlags::Q_CPU);
    }

    // Q-SP: Halted (HALT bit + no pending_sp), no SP DMA, no suspended poll,
    // savable RSP interpreter image (Reset, or Exact/HleCompatibility with
    // quiet image).
    if fabric.sp_halt_wait != SpHaltWait::Halted
        || fabric.active_sp_dma
        || fabric.queued_sp_dma
        || fabric.pending_sp
        || lle_poll_wait.is_some()
        || !rsp_interp_quiet
    {
        quiet_raw.insert(QuietFlags::Q_SP);
    }

    // Q-DP: no pending_dpc/pending_dp/stalled_dpc, no retirements or
    // publications (even redeemed), current >= end, no async/HLE render
    // continuation or raw DPC batch.
    if fabric.pending_dpc
        || fabric.pending_dp
        || fabric.stalled_dpc
        || fabric.dpc_retirements_total != 0
        || fabric.dpc_publications_total != 0
        || fabric.dpc_current_below_end
        || dpc_async_batch_pending
        || dpc_hle_continuation_pending
        || renderer_coherence.pending_raw_dpc_task_batch
    {
        quiet_raw.insert(QuietFlags::Q_DP);
    }

    // Q-PI
    if fabric.pending_pi || fabric.cart_write_active || !pending_pi_completions_empty {
        quiet_raw.insert(QuietFlags::Q_PI);
    }

    // Q-SI
    if fabric.pending_si || !pending_si_completion_none || !completed_pfs_is_plug_empty {
        quiet_raw.insert(QuietFlags::Q_SI);
    }

    // Q-SAVE (raw vs projected R3 §3.3 flash settle; never performs the settle).
    let (flash_pending_raw, flash_cycles_to_ready, flash_would_settle_projected) =
        match flash_pending {
            Some(pending) => {
                let remaining = pending.ready_at.get().saturating_sub(fabric.now);
                (true, Some(remaining), remaining == 0)
            }
            None => (false, None, false),
        };
    let mut quiet_projected = quiet_raw;
    if flash_pending_raw || fabric.pending_eeprom_write {
        quiet_raw.insert(QuietFlags::Q_SAVE);
    }
    if (flash_pending_raw && !flash_would_settle_projected) || fabric.pending_eeprom_write {
        quiet_projected.insert(QuietFlags::Q_SAVE);
    }

    // Q-EV
    if !fabric.q_ev.is_quiet() {
        quiet_raw.insert(QuietFlags::Q_EV);
        quiet_projected.insert(QuietFlags::Q_EV);
    }

    // Q-HOST (split into interrupt/publication vs unresolved GPU targets).
    if !pending_host_interrupt_routes_empty
        || (renderer_present && (renderer_worker_busy || !renderer_coherence.is_idle_for_save()))
    {
        quiet_raw.insert(QuietFlags::Q_HOST_INTR_OR_PUB);
        quiet_projected.insert(QuietFlags::Q_HOST_INTR_OR_PUB);
    }
    if renderer_present && !renderer_worker_busy && renderer_coherence.has_unresolved_gpu_targets()
    {
        quiet_raw.insert(QuietFlags::Q_HOST_GPU_TARGETS);
        quiet_projected.insert(QuietFlags::Q_HOST_GPU_TARGETS);
    }

    ParkAssessment {
        eligibility,
        cut,
        quiet_raw,
        quiet_projected,
        opportunity_ordinal,
        opportunity_instant,
        presentation_outcome,
        overshoot_delta,
        detail: ParkDetail {
            step_index,
            park_kind,
            sim_time: exec_snap.sim_time,
            fabric_now: fabric.now,
            final_target,
            sp_halt_wait: fabric.sp_halt_wait,
            lle_poll_wait,
            rsp_interpreter: rsp_interp_name,
            rsp_interpreter_unsavable: !rsp_interp_quiet,
            dpc_start: fabric.dpc_start,
            dpc_current: fabric.dpc_current,
            dpc_end: fabric.dpc_end,
            dpc_frozen: fabric.dpc_frozen,
            dpc_start_valid: fabric.dpc_start_valid,
            dpc_stalled: fabric.stalled_dpc,
            dpc_discarded_tail: fabric.dpc_discarded_tail,
            dpc_retirements_total: fabric.dpc_retirements_total,
            dpc_retirements_redeemed: fabric.dpc_retirements_redeemed,
            dpc_publications_total: fabric.dpc_publications_total,
            dpc_publications_redeemed: fabric.dpc_publications_redeemed,
            dpc_async_batch_pending,
            dpc_hle_continuation_pending,
            flash_pending_raw,
            flash_cycles_to_ready,
            flash_would_settle_projected,
            eeprom_pending: fabric.pending_eeprom_write,
            renderer_present,
            renderer_worker_busy,
            renderer_coherence,
            today_save_blocker,
            today_load_blocker,
            today_late_capture_failure,
        },
    }
}

/// Complete an external park after `try_run_one_step`,
/// `try_advance_virtual_time`, or `try_resume_held_controller_time_target`.
#[inline]
pub(crate) fn on_external_park(park_kind: ParkKind, final_target: u64, walk_cut_short: bool) {
    if let Some(mut edge) = EDGE.get() {
        edge.park = Some((park_kind, final_target, walk_cut_short));
        EDGE.set(Some(edge));
    }
    if !is_enabled() {
        return;
    }
    let current_epoch = with_executor(|exec| exec.quiet_snapshot().resume_epoch);
    let (
        step_index,
        timeline_gen,
        last_opp_info,
        last_opp_idx,
        crossed_count,
        already_used_strict_raw,
        guest_dispatched_after_walk,
    ) = CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.parks_total = state.parks_total.saturating_add(1);
        let step_index = state.parks_total;
        let step_opps = std::mem::take(&mut state.step_opportunities);
        state.last_opportunity_for_presentation = None;
        let guest_dispatched_after_walk = state
            .walk_end_resume_epoch
            .is_some_and(|walk_epoch| walk_epoch != current_epoch);
        state.walk_end_resume_epoch = None;

        let crossed_count = step_opps.len().saturating_sub(1);
        for &opp_idx in step_opps.iter().take(crossed_count) {
            if let Some(rec) = state.opportunities.get_mut(opp_idx) {
                rec.crossed_with_others = true;
                rec.followed_by_park = false;
            }
            // Crossed-edge misses count toward consecutive-VI gaps.
            state.cur_gap_strict_raw += 1;
            state.max_gap_strict_raw = state.max_gap_strict_raw.max(state.cur_gap_strict_raw);
            state.cur_gap_no_gpu_raw += 1;
            state.max_gap_no_gpu_raw = state.max_gap_no_gpu_raw.max(state.cur_gap_no_gpu_raw);
            state.cur_gap_no_gpu_projected += 1;
            state.max_gap_no_gpu_projected =
                state.max_gap_no_gpu_projected.max(state.cur_gap_no_gpu_projected);
        }

        let last_opp_idx = step_opps.last().copied();
        let last_opp_info = last_opp_idx.and_then(|idx| {
            let rec = state.opportunities.get_mut(idx)?;
            rec.followed_by_park = true;
            rec.crossed_with_others = crossed_count > 0;
            Some((rec.ordinal, rec.instant, rec.timeline_generation, rec.outcome))
        });
        let already_used = last_opp_info
            .is_some_and(|(ord, ..)| state.used_cut_ordinals_strict_raw.contains(&ord));
        (
            step_index,
            state.timeline_generation,
            last_opp_info,
            last_opp_idx,
            crossed_count,
            already_used,
            guest_dispatched_after_walk,
        )
    });
    let _ = crossed_count;

    let assessment = evaluate_park_pure(
        park_kind,
        final_target,
        walk_cut_short,
        step_index,
        last_opp_info,
        timeline_gen,
        already_used_strict_raw,
        guest_dispatched_after_walk,
    );

    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.last_sim_time = assessment.detail.sim_time;

        if assessment.detail.dpc_discarded_tail {
            state.dpc_discarded_tail_parks += 1;
        }
        if assessment.detail.rsp_interpreter == "HleCompatibilityUnavailable" {
            state.rsp_missing_image_parks += 1;
        }
        if assessment.detail.flash_would_settle_projected {
            state.flash_matured_unsettled_parks += 1;
        }
        if assessment.detail.today_save_blocker.is_none()
            && assessment.detail.today_late_capture_failure.is_some()
        {
            state.today_blocker_late_fail_parks += 1;
        }

        if assessment.quiet_raw.count() == 1 {
            if let Some(name) = assessment.quiet_raw.names().into_iter().next() {
                *state.sole_cause_all_parks_raw.entry(name).or_insert(0) += 1;
            }
        }

        let already_used_before = last_opp_info.map_or(CutAlreadyUsed::default(), |(ord, ..)| {
            CutAlreadyUsed {
                strict_raw: state.used_cut_ordinals_strict_raw.contains(&ord),
                no_gpu_raw: state.used_cut_ordinals_no_gpu_raw.contains(&ord),
                no_gpu_projected: state.used_cut_ordinals_no_gpu_projected.contains(&ord),
            }
        });

        if let (Some(opp_idx), Some((ordinal, _, _, _))) = (last_opp_idx, last_opp_info) {
            if let Some(delta) = assessment.overshoot_delta {
                state.overshoot_deltas.push(delta);
                if delta == 0 {
                    state.exact_hits_delta_zero_all_vi_parks += 1;
                }
            }
            if assessment.quiet_raw.contains(QuietFlags::Q_HOST_GPU_TARGETS) {
                state.unresolved_gpu_target_vi_parks += 1;
            }

            let strict_raw_ok = assessment.passes_cut_strict_raw()
                && !state.used_cut_ordinals_strict_raw.contains(&ordinal);
            let no_gpu_raw_ok = assessment.passes_cut_no_gpu_raw()
                && !state.used_cut_ordinals_no_gpu_raw.contains(&ordinal);
            let strict_proj_ok = assessment.passes_cut_strict_projected()
                && !state.used_cut_ordinals_strict_projected.contains(&ordinal);
            let no_gpu_proj_ok = assessment.passes_cut_no_gpu_projected()
                && !state.used_cut_ordinals_no_gpu_projected.contains(&ordinal);

            if strict_raw_ok {
                state.used_cut_ordinals_strict_raw.insert(ordinal);
                state.cur_gap_strict_raw = 0;
                if assessment.overshoot_delta == Some(0) {
                    state.exact_hits_delta_zero_strict_cuts += 1;
                }
            } else {
                state.cur_gap_strict_raw += 1;
                state.max_gap_strict_raw = state.max_gap_strict_raw.max(state.cur_gap_strict_raw);
            }
            if no_gpu_raw_ok {
                state.used_cut_ordinals_no_gpu_raw.insert(ordinal);
                state.cur_gap_no_gpu_raw = 0;
                if assessment.overshoot_delta == Some(0) {
                    state.exact_hits_delta_zero_no_gpu_cuts += 1;
                }
            } else {
                state.cur_gap_no_gpu_raw += 1;
                state.max_gap_no_gpu_raw = state.max_gap_no_gpu_raw.max(state.cur_gap_no_gpu_raw);
            }
            if strict_proj_ok {
                state.used_cut_ordinals_strict_projected.insert(ordinal);
            }
            if no_gpu_proj_ok {
                state.used_cut_ordinals_no_gpu_projected.insert(ordinal);
                state.cur_gap_no_gpu_projected = 0;
            } else {
                state.cur_gap_no_gpu_projected += 1;
                state.max_gap_no_gpu_projected =
                    state.max_gap_no_gpu_projected.max(state.cur_gap_no_gpu_projected);
            }

            if !strict_raw_ok {
                let mut causes = assessment.eligibility.names();
                causes.extend(assessment.cut.names());
                causes.extend(assessment.quiet_raw.names());
                if causes.len() == 1 {
                    *state.sole_cause_vi_parks_raw.entry(causes[0]).or_insert(0) += 1;
                }
                if !causes.is_empty() {
                    let key = causes.join("+");
                    *state.joint_cause_vi_parks_raw.entry(key).or_insert(0) += 1;
                }
            }

            if let Some(rec) = state.opportunities.get_mut(opp_idx) {
                rec.overshoot_delta = assessment.overshoot_delta;
                rec.accepted_strict_raw = strict_raw_ok;
                rec.accepted_no_gpu_raw = no_gpu_raw_ok;
                rec.accepted_strict_projected = strict_proj_ok;
                rec.accepted_no_gpu_projected = no_gpu_proj_ok;
            }
        }

        let current_vi_ordinal = state.next_opportunity_ordinal.saturating_sub(1);
        let mut still_active = Vec::with_capacity(state.active_commands.len());
        let active = std::mem::take(&mut state.active_commands);
        for mut cmd in active {
            cmd.observe_park(&assessment, current_vi_ordinal, already_used_before);
            if cmd.all_resolved() {
                state
                    .completed_commands
                    .push(cmd.finish(step_index, assessment.detail.sim_time, current_vi_ordinal));
            } else {
                still_active.push(cmd);
            }
        }
        state.active_commands = still_active;
        state.last_assessment = Some(assessment);
    });
}

/// Issue a non-invasive scripted SAVE or live LOAD/Undo probe at the current
/// instant. Tracks wait time across all three rules without modifying any
/// session state.
pub fn begin_command_probe(kind: CommandKind, opportunity_limit: u64) -> Option<u64> {
    if !is_enabled() {
        return None;
    }
    let sim_time = crate::sim_time();
    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        let id = state.next_command_id;
        state.next_command_id = id.saturating_add(1);
        let current_vi = state.next_opportunity_ordinal.saturating_sub(1);
        let mut probe = ActiveCommandProbe {
            id,
            kind,
            opportunity_limit: opportunity_limit.max(1),
            request_step: state.parks_total,
            request_cycle: sim_time,
            request_vi_ordinal: current_vi,
            request_wall: Instant::now(),
            today: None,
            quiet_any_strict_raw: None,
            quiet_any_no_gpu_raw: None,
            quiet_cut_strict_raw: None,
            quiet_cut_no_gpu_raw: None,
            quiet_cut_no_gpu_projected: None,
        };
        // If we are already standing at a park, check whether today/quiet_any
        // passes immediately on step 0 (a cut still requires the cut predicate
        // to hold at this park, and K5 ensures each rule checks its own
        // already-used opportunity set so a cut that passed `no_gpu` while
        // failing `strict` cannot be reused at 0 VI wait).
        if let Some(last) = state.last_assessment.clone() {
            let already_used = last
                .opportunity_ordinal
                .map_or(CutAlreadyUsed::default(), |ord| CutAlreadyUsed {
                    strict_raw: state.used_cut_ordinals_strict_raw.contains(&ord),
                    no_gpu_raw: state.used_cut_ordinals_no_gpu_raw.contains(&ord),
                    no_gpu_projected: state.used_cut_ordinals_no_gpu_projected.contains(&ord),
                });
            probe.observe_park(&last, current_vi, already_used);
        }
        if probe.all_resolved() {
            let finished = probe.finish(state.parks_total, sim_time, current_vi);
            state.completed_commands.push(finished);
        } else {
            state.active_commands.push(probe);
        }
        Some(id)
    })
}

/// Snapshot the latest evaluated external park, if any.
pub fn last_park_assessment() -> Option<ParkAssessment> {
    CENSUS.with(|cell| cell.borrow().last_assessment.clone())
}

/// Copy every VI opportunity record observed so far.
pub fn opportunity_records() -> Vec<OpportunityRecord> {
    CENSUS.with(|cell| cell.borrow().opportunities.clone())
}

fn evaluate_triggers(
    opportunities_total: u64,
    cuts: u64,
    max_gap: u64,
    probes: &[CommandProbeRecord],
    select: impl Fn(&CommandProbeRecord) -> &RuleWaitSample,
) -> CosEscalationTriggers {
    let no_cut_in_600_vi = max_gap >= COS_TRIGGER_CONSECUTIVE_VI_LIMIT;

    let mut save_waits = Vec::new();
    let mut load_waits = Vec::new();
    let mut any_unsupported_or_limit_permanent = false;
    for probe in probes {
        let sample = select(probe);
        match sample.outcome {
            CommandWaitOutcome::CutReached
            | CommandWaitOutcome::OpportunityLimit
            | CommandWaitOutcome::CensoredTraceEnd => match probe.kind {
                CommandKind::Save => save_waits.push(sample.vi_opportunities_waited),
                CommandKind::LiveLoadUndo => load_waits.push(sample.vi_opportunities_waited),
            },
            CommandWaitOutcome::Unsupported => {
                any_unsupported_or_limit_permanent = true;
            }
            CommandWaitOutcome::ViOff => {}
        }
    }
    let save_dist = IntDistribution::from_samples(save_waits);
    let load_dist = IntDistribution::from_samples(load_waits);
    let p99_wait_over_60_vi = (save_dist.count > 0 && save_dist.p99 > COS_TRIGGER_P99_VI_LIMIT)
        || (load_dist.count > 0 && load_dist.p99 > COS_TRIGGER_P99_VI_LIMIT);

    let permanent_block =
        any_unsupported_or_limit_permanent || (opportunities_total > 0 && cuts == 0);

    CosEscalationTriggers {
        no_cut_in_600_vi,
        p99_wait_over_60_vi,
        permanent_block,
    }
}

/// Produce an aggregate summary of everything observed so far. Any still-open
/// command probes are snapshotted as `CensoredTraceEnd` lower bounds without
/// clearing the live probes.
pub fn summary() -> CensusSummary {
    CENSUS.with(|cell| {
        let state = cell.borrow();
        let current_vi = state.next_opportunity_ordinal.saturating_sub(1);

        let mut opportunities_qualifying_present = 0u64;
        let mut opportunities_crossed_missed = 0u64;
        let mut opportunities_without_park = 0u64;
        let mut opportunities_skipped_join = 0u64;
        let mut opportunities_unsupported_present = 0u64;
        let mut opportunities_blank = 0u64;
        let mut opportunities_fallback = 0u64;
        let mut cuts_strict_raw = 0u64;
        let mut cuts_no_gpu_raw = 0u64;
        let mut cuts_strict_projected = 0u64;
        let mut cuts_no_gpu_projected = 0u64;

        for rec in &state.opportunities {
            if rec.outcome.qualifies() {
                opportunities_qualifying_present += 1;
            }
            if rec.crossed_with_others && !rec.followed_by_park {
                opportunities_crossed_missed += 1;
            }
            if !rec.followed_by_park {
                opportunities_without_park += 1;
            }
            match rec.outcome {
                PresentationOutcome::SkippedJoin => opportunities_skipped_join += 1,
                PresentationOutcome::UnsupportedOnly => opportunities_unsupported_present += 1,
                PresentationOutcome::CommittedBlankField => opportunities_blank += 1,
                PresentationOutcome::CompletedFallback => opportunities_fallback += 1,
                _ => {}
            }
            if rec.accepted_strict_raw {
                cuts_strict_raw += 1;
            }
            if rec.accepted_no_gpu_raw {
                cuts_no_gpu_raw += 1;
            }
            if rec.accepted_strict_projected {
                cuts_strict_projected += 1;
            }
            if rec.accepted_no_gpu_projected {
                cuts_no_gpu_projected += 1;
            }
        }

        let mut command_probes = state.completed_commands.clone();
        for active in &state.active_commands {
            command_probes.push(active.clone().finish(
                state.parks_total,
                state.last_sim_time,
                current_vi,
            ));
        }

        let opportunities_total = state.opportunities.len() as u64;
        let triggers_strict_raw = evaluate_triggers(
            opportunities_total,
            cuts_strict_raw,
            state.max_gap_strict_raw,
            &command_probes,
            |p| &p.quiet_cut_strict_raw,
        );
        let triggers_no_gpu_raw = evaluate_triggers(
            opportunities_total,
            cuts_no_gpu_raw,
            state.max_gap_no_gpu_raw,
            &command_probes,
            |p| &p.quiet_cut_no_gpu_raw,
        );
        let triggers_no_gpu_projected = evaluate_triggers(
            opportunities_total,
            cuts_no_gpu_projected,
            state.max_gap_no_gpu_projected,
            &command_probes,
            |p| &p.quiet_cut_no_gpu_projected,
        );

        CensusSummary {
            timeline_generation: state.timeline_generation,
            parks_total: state.parks_total,
            opportunities_total,
            opportunities_qualifying_present,
            opportunities_crossed_missed,
            opportunities_without_park,
            opportunities_skipped_join,
            opportunities_unsupported_present,
            opportunities_blank,
            opportunities_fallback,
            cuts_strict_raw,
            cuts_no_gpu_raw,
            cuts_strict_projected,
            cuts_no_gpu_projected,
            exact_hits_delta_zero_all_vi_parks: state.exact_hits_delta_zero_all_vi_parks,
            exact_hits_delta_zero_strict_cuts: state.exact_hits_delta_zero_strict_cuts,
            exact_hits_delta_zero_no_gpu_cuts: state.exact_hits_delta_zero_no_gpu_cuts,
            overshoot_delta: IntDistribution::from_samples(state.overshoot_deltas.clone()),
            max_consecutive_vi_without_cut_strict_raw: state.max_gap_strict_raw,
            max_consecutive_vi_without_cut_no_gpu_raw: state.max_gap_no_gpu_raw,
            max_consecutive_vi_without_cut_no_gpu_projected: state.max_gap_no_gpu_projected,
            sole_cause_vi_parks_raw: state.sole_cause_vi_parks_raw.clone(),
            joint_cause_vi_parks_raw: state.joint_cause_vi_parks_raw.clone(),
            sole_cause_all_parks_raw: state.sole_cause_all_parks_raw.clone(),
            dpc_discarded_tail_parks: state.dpc_discarded_tail_parks,
            rsp_missing_image_parks: state.rsp_missing_image_parks,
            unresolved_gpu_target_vi_parks: state.unresolved_gpu_target_vi_parks,
            flash_matured_unsettled_parks: state.flash_matured_unsettled_parks,
            today_blocker_late_fail_parks: state.today_blocker_late_fail_parks,
            command_probes,
            triggers_strict_raw,
            triggers_no_gpu_raw,
            triggers_no_gpu_projected,
        }
    })
}

/// Evaluate pure quiet snapshot directly on a standalone `FabricQuietSnapshot`
/// (utility for unit/B0 synthetic tests on `DeviceFabric`).
pub fn fabric_quiet_flags(fabric: &FabricQuietSnapshot) -> QuietFlags {
    let mut flags = QuietFlags::NONE;
    if fabric.has_due_event_at_or_before_now {
        flags.insert(QuietFlags::Q_CLOCK);
    }
    if fabric.sp_halt_wait != SpHaltWait::Halted
        || fabric.active_sp_dma
        || fabric.queued_sp_dma
        || fabric.pending_sp
    {
        flags.insert(QuietFlags::Q_SP);
    }
    if fabric.pending_dpc
        || fabric.pending_dp
        || fabric.stalled_dpc
        || fabric.dpc_retirements_total != 0
        || fabric.dpc_publications_total != 0
        || fabric.dpc_current_below_end
    {
        flags.insert(QuietFlags::Q_DP);
    }
    if fabric.pending_pi || fabric.cart_write_active {
        flags.insert(QuietFlags::Q_PI);
    }
    if fabric.pending_si {
        flags.insert(QuietFlags::Q_SI);
    }
    if fabric.pending_eeprom_write {
        flags.insert(QuietFlags::Q_SAVE);
    }
    if !fabric.q_ev.is_quiet() {
        flags.insert(QuietFlags::Q_EV);
    }
    flags
}

/// Emit one machine-readable summary line to stderr during process exit when
/// `FN64_SAVE_MOMENT_CENSUS=1` was armed via environment (e.g. `k10-probe` or
/// Static AOT probe binaries). No-op when disabled or armed programmatically.
pub(crate) fn report_env_exit_summary() {
    if !env_enabled() {
        return;
    }
    let s = summary();
    if s.parks_total == 0 && s.opportunities_total == 0 {
        return;
    }
    let fmt_causes = |map: &BTreeMap<&'static str, u64>| -> String {
        let mut items: Vec<(&str, u64)> = map.iter().map(|(&k, &v)| (k, v)).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        items.truncate(8);
        let parts: Vec<String> = items
            .into_iter()
            .map(|(k, v)| format!("\"{k}\":{v}"))
            .collect();
        format!("{{{}}}", parts.join(","))
    };
    let fmt_joint = |map: &BTreeMap<String, u64>| -> String {
        let mut items: Vec<(&str, u64)> = map.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        items.truncate(8);
        let parts: Vec<String> = items
            .into_iter()
            .map(|(k, v)| format!("\"{k}\":{v}"))
            .collect();
        format!("{{{}}}", parts.join(","))
    };
    let d = s.overshoot_delta;
    eprintln!(
        "[fn64-save-moment-census] {{\"parks_total\":{},\"opportunities_total\":{},\"opportunities_qualifying_present\":{},\"opportunities_crossed_missed\":{},\"cuts_strict_raw\":{},\"cuts_no_gpu_raw\":{},\"cuts_strict_projected\":{},\"cuts_no_gpu_projected\":{},\"exact_hits_delta_zero_all_vi_parks\":{},\"exact_hits_delta_zero_strict_cuts\":{},\"exact_hits_delta_zero_no_gpu_cuts\":{},\"overshoot_delta\":{{\"count\":{},\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}},\"max_gap_strict_raw\":{},\"max_gap_no_gpu_raw\":{},\"max_gap_no_gpu_projected\":{},\"unresolved_gpu_target_vi_parks\":{},\"dpc_discarded_tail_parks\":{},\"rsp_missing_image_parks\":{},\"flash_matured_unsettled_parks\":{},\"today_blocker_late_fail_parks\":{},\"sole_cause_vi_parks_raw\":{},\"joint_cause_vi_parks_raw\":{}}}",
        s.parks_total,
        s.opportunities_total,
        s.opportunities_qualifying_present,
        s.opportunities_crossed_missed,
        s.cuts_strict_raw,
        s.cuts_no_gpu_raw,
        s.cuts_strict_projected,
        s.cuts_no_gpu_projected,
        s.exact_hits_delta_zero_all_vi_parks,
        s.exact_hits_delta_zero_strict_cuts,
        s.exact_hits_delta_zero_no_gpu_cuts,
        d.count,
        d.p50,
        d.p95,
        d.p99,
        d.max,
        s.max_consecutive_vi_without_cut_strict_raw,
        s.max_consecutive_vi_without_cut_no_gpu_raw,
        s.max_consecutive_vi_without_cut_no_gpu_projected,
        s.unresolved_gpu_target_vi_parks,
        s.dpc_discarded_tail_parks,
        s.rsp_missing_image_parks,
        s.flash_matured_unsettled_parks,
        s.today_blocker_late_fail_parks,
        fmt_causes(&s.sole_cause_vi_parks_raw),
        fmt_joint(&s.joint_cause_vi_parks_raw),
    );
}

#[cfg(test)]
#[path = "save_moment_census_tests.rs"]
mod tests;

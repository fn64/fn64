//! Pure multi-subframe cadence lock state machine and exact integer-rational
//! host deadline phase scheduler.
//!
//! Strictly decoupled from the guest simulation clock: observes committed VI
//! retrace ordinals and emulated timestamps, locks onto steady source cadence,
//! and maps host presentation deadlines onto strictly monotonic clamped phases
//! `alpha in [0, 1]` using integer tick ratios until final float conversion.

use std::cmp::Ordering;

use super::scene::{InterpSkipReason, MotionGuardPolicy, RetraceOrdinal};
use super::{InterpolationAlpha, ViStandard};

/// Exact rational interpolation phase `numerator / denominator` in `[0, 1]`,
/// kept in reduced integer form until final float conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RationalAlpha {
    numerator: u64,
    denominator: u64,
}

impl RationalAlpha {
    pub const ZERO: Self = Self {
        numerator: 0,
        denominator: 1,
    };
    pub const ONE: Self = Self {
        numerator: 1,
        denominator: 1,
    };

    /// Construct a reduced rational alpha in `[0, 1]`. Returns `None` if
    /// `denominator == 0` or `numerator > denominator`.
    pub const fn try_new(numerator: u64, denominator: u64) -> Option<Self> {
        if denominator == 0 || numerator > denominator {
            return None;
        }
        if numerator == 0 {
            return Some(Self::ZERO);
        }
        if numerator == denominator {
            return Some(Self::ONE);
        }
        let g = gcd_u64(numerator, denominator);
        Some(Self {
            numerator: numerator / g,
            denominator: denominator / g,
        })
    }

    /// Construct from a signed numerator over a positive denominator, clamping
    /// cleanly to `[0, 1]` with zero extrapolation.
    pub const fn from_clamped_i128(numerator: i128, denominator: u64) -> Option<Self> {
        if denominator == 0 {
            return None;
        }
        if numerator <= 0 {
            return Some(Self::ZERO);
        }
        let den = denominator as i128;
        if numerator >= den {
            return Some(Self::ONE);
        }
        Self::try_new(numerator as u64, denominator)
    }

    pub const fn numerator(self) -> u64 {
        self.numerator
    }

    pub const fn denominator(self) -> u64 {
        self.denominator
    }

    pub const fn is_zero(self) -> bool {
        self.numerator == 0
    }

    pub const fn is_one(self) -> bool {
        self.numerator == self.denominator
    }

    pub const fn is_interior(self) -> bool {
        self.numerator > 0 && self.numerator < self.denominator
    }

    /// Convert to `f64` with exact `0.0` and `1.0` endpoints.
    pub fn to_f64(self) -> f64 {
        if self.numerator == 0 {
            0.0
        } else if self.numerator == self.denominator {
            1.0
        } else {
            (self.numerator as f64) / (self.denominator as f64)
        }
    }

    /// Convert to `InterpolationAlpha` (`f32`), preserving exact endpoints.
    pub fn to_interpolation_alpha(self) -> InterpolationAlpha {
        if self.numerator == 0 {
            InterpolationAlpha::ZERO
        } else if self.numerator == self.denominator {
            InterpolationAlpha::ONE
        } else {
            InterpolationAlpha::try_new((self.to_f64() as f32).clamp(0.0, 1.0))
                .expect("clamped finite rational alpha is in [0, 1]")
        }
    }
}

impl PartialOrd for RationalAlpha {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RationalAlpha {
    fn cmp(&self, other: &Self) -> Ordering {
        let lhs = u128::from(self.numerator) * u128::from(other.denominator);
        let rhs = u128::from(other.numerator) * u128::from(self.denominator);
        lhs.cmp(&rhs)
    }
}

/// One measured distinct-scene interval retained in the diagnostic ring buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneIntervalSample {
    pub retrace_delta: u64,
    pub duration_ns: u64,
}

/// Cadence lock state machine (`Off -> Priming -> Locked -> Hold / Reset`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CadenceState {
    Off,
    Priming {
        consecutive_equal: usize,
        candidate_retraces: Option<u64>,
    },
    Locked {
        interval_retraces: u64,
        interval_duration_ns: u64,
    },
    Hold {
        last_interval_retraces: u64,
        last_interval_duration_ns: u64,
    },
    Reset {
        reason: InterpSkipReason,
    },
}

/// Outcome of observing one completed VI field in [`CadenceStateMachine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CadenceObservation {
    /// Motion is disabled (`Off`); no state updated.
    Disabled,
    /// Duplicate VI / HUD-only / stationary field within an active interval;
    /// origin is preserved.
    DuplicateOrHudOnlyPreserved { state: CadenceState },
    /// Stationary run elapsed past its locked interval; hold final endpoint and
    /// sleep without waking until fresh 3D motion arrives.
    EnteredHold { state: CadenceState },
    /// Distinct 3D scene update recorded while priming or re-acquiring.
    PrimingUpdate { state: CadenceState },
    /// Locked steady cadence interval accepted for interpolation.
    LockedIntervalAccepted {
        interval_retraces: u64,
        interval_duration_ns: u64,
    },
    /// Cadence broke (ordinal gap, timestamp regression, variable cadence, or
    /// long gap); caller must snap to current frame and re-prime.
    ResetRequired { reason: InterpSkipReason },
}

/// Zero-allocation cadence lock state machine tracking the last 8 distinct
/// scene intervals for diagnostics.
#[derive(Clone, Debug)]
pub struct CadenceStateMachine {
    state: CadenceState,
    last_retrace: Option<RetraceOrdinal>,
    last_timestamp_ns: Option<u64>,
    last_scene_change_retrace: Option<RetraceOrdinal>,
    last_scene_change_timestamp_ns: Option<u64>,
    anchor_duration_ns: Option<u64>,
    recent_intervals: [Option<SceneIntervalSample>; 8],
    recent_cursor: usize,
    recent_len: usize,
}

impl Default for CadenceStateMachine {
    fn default() -> Self {
        Self::new(false)
    }
}

impl CadenceStateMachine {
    pub const DIAGNOSTIC_HISTORY_LEN: usize = 8;

    pub const fn new(enabled: bool) -> Self {
        Self {
            state: if enabled {
                CadenceState::Priming {
                    consecutive_equal: 0,
                    candidate_retraces: None,
                }
            } else {
                CadenceState::Off
            },
            last_retrace: None,
            last_timestamp_ns: None,
            last_scene_change_retrace: None,
            last_scene_change_timestamp_ns: None,
            anchor_duration_ns: None,
            recent_intervals: [None; Self::DIAGNOSTIC_HISTORY_LEN],
            recent_cursor: 0,
            recent_len: 0,
        }
    }

    pub const fn state(&self) -> CadenceState {
        self.state
    }

    pub const fn is_locked(&self) -> bool {
        matches!(self.state, CadenceState::Locked { .. })
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if !enabled {
            *self = Self::new(false);
        } else if matches!(self.state, CadenceState::Off) {
            *self = Self::new(true);
        }
    }

    pub fn reset(&mut self, reason: InterpSkipReason) {
        if matches!(self.state, CadenceState::Off) {
            return;
        }
        self.state = CadenceState::Reset { reason };
        self.last_retrace = None;
        self.last_timestamp_ns = None;
        self.last_scene_change_retrace = None;
        self.last_scene_change_timestamp_ns = None;
        self.anchor_duration_ns = None;
    }

    /// Return up to the last 8 measured distinct-scene intervals in
    /// chronological order.
    pub fn recent_intervals(&self) -> Vec<SceneIntervalSample> {
        let mut out = Vec::with_capacity(self.recent_len);
        let start = if self.recent_len < Self::DIAGNOSTIC_HISTORY_LEN {
            0
        } else {
            self.recent_cursor
        };
        for i in 0..self.recent_len {
            let idx = (start + i) % Self::DIAGNOSTIC_HISTORY_LEN;
            if let Some(sample) = self.recent_intervals[idx] {
                out.push(sample);
            }
        }
        out
    }

    /// Observe one completed VI field once on the producer before coalescing.
    pub fn observe_field(
        &mut self,
        retrace: RetraceOrdinal,
        timestamp_ns: u64,
        scene_changed: bool,
        vi_standard: ViStandard,
        policy: &MotionGuardPolicy,
    ) -> CadenceObservation {
        if matches!(self.state, CadenceState::Off) {
            return CadenceObservation::Disabled;
        }

        // Enforce consecutive retrace ordinals and strictly increasing timestamps.
        if let Some(prev_retrace) = self.last_retrace {
            if retrace.get() != prev_retrace.get().saturating_add(1) {
                self.reset(InterpSkipReason::OrdinalGap);
                return CadenceObservation::ResetRequired {
                    reason: InterpSkipReason::OrdinalGap,
                };
            }
        }
        if let Some(prev_ts) = self.last_timestamp_ns {
            if timestamp_ns <= prev_ts {
                self.reset(InterpSkipReason::NonMonotonicTimestamp);
                return CadenceObservation::ResetRequired {
                    reason: InterpSkipReason::NonMonotonicTimestamp,
                };
            }
        }
        self.last_retrace = Some(retrace);
        self.last_timestamp_ns = Some(timestamp_ns);

        if !scene_changed {
            // Duplicate VI, repeated buffer, or HUD-only change never resets
            // the interpolation origin. Once a stationary run outlives its
            // locked interval, enter Hold and sleep until fresh motion arrives.
            if let (
                CadenceState::Locked {
                    interval_retraces,
                    interval_duration_ns,
                },
                Some(last_change),
            ) = (self.state, self.last_scene_change_retrace)
            {
                if retrace.get().saturating_sub(last_change.get()) >= interval_retraces {
                    self.state = CadenceState::Hold {
                        last_interval_retraces: interval_retraces,
                        last_interval_duration_ns: interval_duration_ns,
                    };
                    return CadenceObservation::EnteredHold { state: self.state };
                }
            }
            return CadenceObservation::DuplicateOrHudOnlyPreserved { state: self.state };
        }

        // A distinct 3D scene commit arrived.
        let Some(prev_change_retrace) = self.last_scene_change_retrace else {
            self.last_scene_change_retrace = Some(retrace);
            self.last_scene_change_timestamp_ns = Some(timestamp_ns);
            self.state = CadenceState::Priming {
                consecutive_equal: 0,
                candidate_retraces: None,
            };
            return CadenceObservation::PrimingUpdate { state: self.state };
        };
        let prev_change_ts = self
            .last_scene_change_timestamp_ns
            .expect("timestamp recorded alongside scene change retrace");

        let retrace_delta = retrace.get().saturating_sub(prev_change_retrace.get());
        let duration_ns = timestamp_ns.saturating_sub(prev_change_ts);

        self.last_scene_change_retrace = Some(retrace);
        self.last_scene_change_timestamp_ns = Some(timestamp_ns);

        // Returning from Hold after a stationary pause must snap and re-prime.
        if matches!(self.state, CadenceState::Hold { .. }) {
            self.anchor_duration_ns = None;
            self.state = CadenceState::Priming {
                consecutive_equal: 0,
                candidate_retraces: None,
            };
            return CadenceObservation::ResetRequired {
                reason: InterpSkipReason::StationarySceneHold,
            };
        }

        if retrace_delta == 0 || duration_ns == 0 {
            self.reset(InterpSkipReason::NonMonotonicTimestamp);
            return CadenceObservation::ResetRequired {
                reason: InterpSkipReason::NonMonotonicTimestamp,
            };
        }

        if retrace_delta > policy.max_interval_fields(vi_standard) {
            self.push_interval(SceneIntervalSample {
                retrace_delta,
                duration_ns,
            });
            self.anchor_duration_ns = None;
            self.state = CadenceState::Priming {
                consecutive_equal: 0,
                candidate_retraces: None,
            };
            return CadenceObservation::ResetRequired {
                reason: InterpSkipReason::LongFieldInterval,
            };
        }

        self.push_interval(SceneIntervalSample {
            retrace_delta,
            duration_ns,
        });

        let required_lock = policy.cadence_lock_intervals.max(1);
        match self.state {
            CadenceState::Locked {
                interval_retraces,
                interval_duration_ns,
            } => {
                if retrace_delta == interval_retraces
                    && duration_within_tolerance(
                        duration_ns,
                        interval_duration_ns,
                        policy.cadence_duration_tolerance,
                    )
                {
                    self.state = CadenceState::Locked {
                        interval_retraces,
                        interval_duration_ns: duration_ns,
                    };
                    CadenceObservation::LockedIntervalAccepted {
                        interval_retraces,
                        interval_duration_ns: duration_ns,
                    }
                } else {
                    // Variable cadence detected: snap and re-prime from this
                    // new candidate interval.
                    self.anchor_duration_ns = Some(duration_ns);
                    self.state = CadenceState::Priming {
                        consecutive_equal: 1,
                        candidate_retraces: Some(retrace_delta),
                    };
                    CadenceObservation::ResetRequired {
                        reason: InterpSkipReason::CadenceNotLocked,
                    }
                }
            }
            CadenceState::Priming {
                consecutive_equal,
                candidate_retraces,
            } => {
                let matches_candidate = candidate_retraces == Some(retrace_delta)
                    && self.anchor_duration_ns.is_some_and(|anchor| {
                        duration_within_tolerance(
                            duration_ns,
                            anchor,
                            policy.cadence_duration_tolerance,
                        )
                    });
                let next_count = if matches_candidate {
                    consecutive_equal + 1
                } else {
                    self.anchor_duration_ns = Some(duration_ns);
                    1
                };
                if next_count >= required_lock {
                    self.state = CadenceState::Locked {
                        interval_retraces: retrace_delta,
                        interval_duration_ns: duration_ns,
                    };
                    CadenceObservation::LockedIntervalAccepted {
                        interval_retraces: retrace_delta,
                        interval_duration_ns: duration_ns,
                    }
                } else {
                    self.state = CadenceState::Priming {
                        consecutive_equal: next_count,
                        candidate_retraces: Some(retrace_delta),
                    };
                    CadenceObservation::PrimingUpdate { state: self.state }
                }
            }
            CadenceState::Reset { .. } => {
                self.anchor_duration_ns = Some(duration_ns);
                self.state = CadenceState::Priming {
                    consecutive_equal: 1,
                    candidate_retraces: Some(retrace_delta),
                };
                CadenceObservation::PrimingUpdate { state: self.state }
            }
            CadenceState::Off | CadenceState::Hold { .. } => unreachable!(),
        }
    }

    fn push_interval(&mut self, sample: SceneIntervalSample) {
        self.recent_intervals[self.recent_cursor] = Some(sample);
        self.recent_cursor = (self.recent_cursor + 1) % Self::DIAGNOSTIC_HISTORY_LEN;
        if self.recent_len < Self::DIAGNOSTIC_HISTORY_LEN {
            self.recent_len += 1;
        }
    }
}

/// Active pair timeline window for mapping host presentation deadlines onto
/// strictly monotonic interpolation phases `alpha in [0, 1]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivePairTimeline {
    /// Emulated guest timestamp of `A` (`prev`).
    pub guest_prev_ns: u64,
    /// Emulated guest timestamp of `B` (`curr`).
    pub guest_curr_ns: u64,
    /// Source interval duration `D = guest_curr_ns - guest_prev_ns` (> 0).
    pub interval_ns: u64,
    /// Host presentation origin mapped to `B` at 1× playout (`alpha = 0` at
    /// `host_origin_ns`, `alpha = 1` at `host_origin_ns + interval_ns`).
    pub host_origin_ns: u64,
    last_emitted_alpha: Option<RationalAlpha>,
    last_deadline_ns: Option<u64>,
}

impl ActivePairTimeline {
    /// Create a timeline for accepted pair `(A@guest_prev_ns, B@guest_curr_ns)`
    /// anchored at `host_origin_ns` on the monotonic host timeline.
    pub const fn try_new(
        guest_prev_ns: u64,
        guest_curr_ns: u64,
        host_origin_ns: u64,
    ) -> Option<Self> {
        if guest_curr_ns <= guest_prev_ns {
            return None;
        }
        Some(Self {
            guest_prev_ns,
            guest_curr_ns,
            interval_ns: guest_curr_ns - guest_prev_ns,
            host_origin_ns,
            last_emitted_alpha: None,
            last_deadline_ns: None,
        })
    }

    /// Evaluate `alpha = clamp((h - host_origin_ns) / D, 0, 1)` at host
    /// presentation deadline `h_ns` using integer tick ratios.
    ///
    /// Enforces strictly monotonic phase clamping (never rewinds backwards,
    /// never extrapolates past `1.0`, never mutates guest time).
    pub fn evaluate_deadline(&mut self, deadline_ns: u64) -> Result<RationalAlpha, InterpSkipReason> {
        if let Some(prev_h) = self.last_deadline_ns {
            if deadline_ns < prev_h {
                return Err(InterpSkipReason::NonMonotonicTimestamp);
            }
        }
        let delta = i128::from(deadline_ns) - i128::from(self.host_origin_ns);
        let mut alpha = RationalAlpha::from_clamped_i128(delta, self.interval_ns)
            .ok_or(InterpSkipReason::NonMonotonicTimestamp)?;
        if let Some(prev_alpha) = self.last_emitted_alpha {
            if alpha < prev_alpha {
                alpha = prev_alpha;
            }
        }
        self.last_deadline_ns = Some(deadline_ns);
        self.last_emitted_alpha = Some(alpha);
        Ok(alpha)
    }

    /// True if a new scene `C` arriving at `next_host_origin_ns` overtakes this
    /// pair before its endpoint (`next_host_origin_ns < host_origin_ns + interval_ns`).
    pub const fn is_overtaken_by(&self, next_host_origin_ns: u64) -> bool {
        next_host_origin_ns < self.host_origin_ns.saturating_add(self.interval_ns)
    }

    /// True if `deadline_ns` is strictly past the pair's end (`alpha == 1` hold).
    pub const fn is_late_hold(&self, deadline_ns: u64) -> bool {
        deadline_ns > self.host_origin_ns.saturating_add(self.interval_ns)
    }
}

/// Exact integer-rational host display pacer preserving fractional phase across
/// consecutive source intervals (including 20/25/30/50/60 Hz -> 60/120 Hz and
/// arbitrary VRR deadlines).
///
/// Uses a single phase accumulator in `1 / (host_hz * source_hz)` units so 10+
/// minute virtual-clock runs accumulate zero floating-point drift, never emit
/// duplicate endpoints when `C` lands on `B`'s exact deadline, and never burst
/// catch-up ticks on skipped deadlines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostPhasePacer {
    host_hz: u32,
    source_hz: u32,
    /// Current positive offset from the start of the active source interval in
    /// `1 / host_hz` ticks (`1..=source_hz`, scaled by `source_hz` numerator).
    phase_num: u64,
    slot_index: u64,
}

/// One scheduled host display slot emitted by [`HostPhasePacer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledHostSlot {
    pub slot_index: u64,
    pub alpha: RationalAlpha,
}

impl HostPhasePacer {
    pub const fn try_new(host_hz: u32, source_hz: u32) -> Option<Self> {
        if host_hz == 0 || source_hz == 0 {
            return None;
        }
        Some(Self {
            host_hz,
            source_hz,
            phase_num: source_hz as u64,
            slot_index: 0,
        })
    }

    pub const fn host_hz(self) -> u32 {
        self.host_hz
    }

    pub const fn source_hz(self) -> u32 {
        self.source_hz
    }

    pub const fn slot_index(self) -> u64 {
        self.slot_index
    }

    /// Re-anchor phase once (startup or explicit reset only; never per VI).
    pub fn reanchor(&mut self) {
        self.phase_num = u64::from(self.source_hz);
    }

    /// Advance by one source interval and emit all host display slots whose
    /// deadlines fall in `(0, 1]` of this interval.
    ///
    /// - At exact `120 Hz` host over `20/30/60 Hz` source: emits
    ///   `1/6..6/6`, `1/4..4/4`, `1/2, 1`.
    /// - At exact `120 Hz` host over PAL `25/50 Hz` source: emits exactly 24
    ///   slots over 5 and 10 source intervals respectively with zero drift.
    /// - When `host_hz <= source_hz`: emits one slot at `RationalAlpha::ONE`.
    pub fn advance_source_interval(&mut self) -> Vec<ScheduledHostSlot> {
        let g = u64::from(self.source_hz);
        let t = u64::from(self.host_hz);
        if t <= g {
            let slot = ScheduledHostSlot {
                slot_index: self.slot_index,
                alpha: RationalAlpha::ONE,
            };
            self.slot_index = self.slot_index.saturating_add(1);
            return vec![slot];
        }
        let mut out = Vec::with_capacity((t.div_ceil(g) + 1) as usize);
        while self.phase_num <= t {
            let alpha = RationalAlpha::try_new(self.phase_num, t)
                .expect("phase_num in 1..=t is a valid rational alpha");
            out.push(ScheduledHostSlot {
                slot_index: self.slot_index,
                alpha,
            });
            self.slot_index = self.slot_index.saturating_add(1);
            self.phase_num += g;
        }
        self.phase_num -= t;
        out
    }

    /// Skip `expired_slots` missed host ticks without emitting a catch-up burst,
    /// advancing the fractional phase accumulator cleanly to the next valid
    /// future slot.
    pub fn skip_expired_slots(&mut self, expired_slots: u64) {
        if expired_slots == 0 || self.host_hz <= self.source_hz {
            return;
        }
        let g = u64::from(self.source_hz);
        let t = u64::from(self.host_hz);
        self.slot_index = self.slot_index.saturating_add(expired_slots);
        let advance = (expired_slots % t).saturating_mul(g);
        let total = self.phase_num.saturating_add(advance);
        let rem = total % t;
        self.phase_num = if rem == 0 { t } else { rem };
    }
}

fn duration_within_tolerance(actual_ns: u64, reference_ns: u64, tol: f64) -> bool {
    if reference_ns == 0 {
        return false;
    }
    let diff = actual_ns.abs_diff(reference_ns) as f64;
    (diff / (reference_ns as f64)) <= tol
}

const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

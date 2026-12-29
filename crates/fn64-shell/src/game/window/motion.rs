//! Slice 1E window-thread 120 Hz guarded 3D motion playout controller.
//!
//! Owns:
//! - V1 prerequisite validation (120 Hz target, visible shared-device wgpu
//!   surface, 2× Direct, MSAA Off) with truthful inactive reasons that NEVER
//!   rewrite user settings.
//! - Automatic suspension on `Off`, F1 settings/pause, open drawer, occlusion,
//!   netplay, fast-forward, diagnostic/every-field delivery, or repeated
//!   deadline pressure (2 consecutive misses or 3 misses in 120 slots -> 120
//!   completed guest fields cooldown before re-priming).
//! - Pending-free 120 Hz deadline scheduling (`next_deadline()`) backed by
//!   `fn64_render_wgpu::interpolation::{MotionPlanner, ActivePairTimeline}`.
//! - At most one in-flight + one replaceable pending motion slot on the
//!   presentation geometry worker, resolved non-blockingly by `(epoch,
//!   prev_seq, curr_seq, overlay_rev, deadline_index)`.
//! - Distinct guest-frame vs interpolated-subframe telemetry; marks
//!   `SubframeInterpolationState::Active` ONLY after a real interior sample
//!   (`0 < alpha < 1`) is submitted.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fn64_render::PresentedPostViField;
use fn64_render_wgpu::hle::HleViewSample;
use fn64_render_wgpu::interpolation::{
    ActivePairTimeline, CadenceState, InterpSkipReason, MotionGuardPolicy, MotionPlanner,
    OverlayRevision, PlannedPair, PlannerIngestOutcome, RationalAlpha,
    SubframeInterpolationState,
};
use fn64_render_wgpu::{
    GpuComposedImage, MotionEndpointKey, MotionEndpoints, MotionRenderRefusal, MotionSlotKey,
    MotionSlotRequest, PresentationGeometryControl, PresentationGeometryScale, PresentationMsaa,
};

use crate::game::protocol::MotionPairToken;
use crate::video_config::{
    FrameRateTarget, MotionInterpolation, MsaaMode, ResolvedScale, UpscaleStyle, VideoConfig,
};

/// 120 Hz display slot period (`1 / 120 s` = `8,333,333.33… ns`).
const HOST_HZ_120: u64 = 120;
const SLOT_PRESSURE_WINDOW: usize = 120;
const PRESSURE_CONSECUTIVE_LIMIT: u32 = 2;
const PRESSURE_WINDOW_LIMIT: usize = 3;
const PRESSURE_COOLDOWN_FIELDS: u32 = 120;

/// Live context evaluated every sync/tick to decide whether guarded 3D motion
/// may run or must immediately suspend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MotionContext {
    pub motion_setting: MotionInterpolation,
    pub frame_rate: FrameRateTarget,
    pub scale: ResolvedScale,
    pub upscale_style: UpscaleStyle,
    pub msaa: MsaaMode,
    pub has_wgpu_geometry: bool,
    pub has_shared_device: bool,
    pub overlay_open: bool,
    pub drawer_visible: bool,
    pub surface_occluded: bool,
    pub netplay_active: bool,
    pub fast_forward_active: bool,
    pub needs_every_presentation: bool,
}

impl MotionContext {
    /// Return the exact truthful reason why V1 guarded 3D motion cannot run,
    /// or `None` when all prerequisites and suspend guards are clear.
    /// Never rewrites any user setting.
    pub(crate) fn block_reason(self) -> Option<&'static str> {
        if !self.motion_setting.is_enabled() {
            return Some("Off");
        }
        if self.overlay_open {
            return Some("Suspended while settings or pause is open");
        }
        if self.drawer_visible {
            return Some("Suspended while drawer is open");
        }
        if self.surface_occluded {
            return Some("Suspended while window is hidden");
        }
        if self.netplay_active {
            return Some("Suspended during online netplay");
        }
        if self.fast_forward_active {
            return Some("Suspended during fast-forward");
        }
        if self.needs_every_presentation {
            return Some("Suspended in diagnostic every-field mode");
        }
        if !self.has_wgpu_geometry || !self.has_shared_device {
            return Some("Requires visible wgpu shared-device renderer");
        }
        if self.frame_rate != FrameRateTarget::Hz120 {
            return Some(match self.frame_rate {
                FrameRateTarget::Native => "Requires 120 Hz frame rate (currently Native)",
                FrameRateTarget::Hz30 => "Requires 120 Hz frame rate (currently 30 Hz)",
                FrameRateTarget::Hz60 => "Requires 120 Hz frame rate (currently 60 Hz)",
                FrameRateTarget::Hz120 => unreachable!(),
            });
        }
        if self.scale != ResolvedScale::X2 {
            return Some(match self.scale {
                ResolvedScale::X1 => "Requires 2× resolution (currently 1×)",
                ResolvedScale::X4 => "Requires 2× resolution (currently 4×)",
                ResolvedScale::X2 => unreachable!(),
            });
        }
        if self.upscale_style != UpscaleStyle::CrispHd {
            return Some("Requires Crisp HD (Direct) upscale style");
        }
        if self.msaa != MsaaMode::Off {
            return Some("Requires MSAA Off (currently 4×)");
        }
        None
    }
}

/// Distinct telemetry counters keeping guest frames and interpolated subframes
/// strictly separate (§4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MotionTelemetry {
    pub guest_frames_presented: u64,
    pub interior_subframes_submitted: u64,
    pub endpoint_subframes_submitted: u64,
    pub subframes_skipped_by_surface: u64,
    pub missed_slots: u64,
    pub snaps_on_cut_or_guard: u64,
    pub pressure_suspends: u64,
    pub distinct_scene_hz: Option<u16>,
    pub active_delay_us: Option<u32>,
}

/// Whether `WindowApp::present` should immediately blit newly arrived guest
/// frame `B` to the swapchain, or defer `B` while the 120 Hz monotonic
/// timeline renders `A (α=0) → A+¼ → A+½ → A+¾ → B (α=1)` (preventing the
/// `B, A+¼, A+½, A+¾, B` rewind flash forbidden by spec §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuestFramePresentAction {
    /// Blit the newly staged ordinary current frame immediately (Off, priming,
    /// cut/guard rejection, suspend, fallback, or overlay active).
    PresentOrdinaryCurrent,
    /// Pair `(A, B)` was accepted for monotonic interpolation: keep `A`
    /// visible on screen while `B` remains staged for cuts/snaps and the 120 Hz
    /// timeline advances monotonically across `A → B`.
    DeferCurrentForMonotonicInterpolation,
}

/// Action the window event loop should execute at a 120 Hz motion deadline.
pub(crate) enum MotionDeadlineAction {
    /// No motion present is due right now.
    None,
    /// Present this ready resident interpolated texture without touching
    /// guest payloads, `PreparedRecord`, audio, input, or HD coverage.
    PresentResident {
        image: Arc<GpuComposedImage>,
        alpha: RationalAlpha,
    },
    /// Hold the last safe displayed image for at most one missed slot.
    HoldOneSlot,
    /// Snap immediately back to the ordinary current image and reset.
    SnapToOrdinary,
}

struct ActiveJobState {
    slot_key: MotionSlotKey,
    alpha: RationalAlpha,
    deadline: Instant,
}

struct ActivePairState {
    pair: Arc<PlannedPair>,
    prev_sample: Arc<HleViewSample>,
    curr_sample: Arc<HleViewSample>,
    native_field: PresentedPostViField,
    timeline: ActivePairTimeline,
}

/// Outcome of attempting to enqueue the next 120 Hz motion slot on the worker.
enum EnqueueSlotOutcome {
    Enqueued,
    LateHold,
    Failed(&'static str),
}

/// Window-thread 120 Hz guarded 3D motion controller.
pub(crate) struct WindowMotionController {
    planner: MotionPlanner,
    capture_active: bool,
    subframe_active: bool,
    active_pair: Option<ActivePairState>,
    /// True whenever guest frame B was deferred for monotonic A→B interpolation
    /// and has not yet been presented (either via α=1 or an ordinary snap).
    deferred_current_pending: bool,
    /// Deferred snap deadline armed if pre-submitting a follow-up slot fails
    /// after an interior subframe already presented while frame B is still pending.
    pending_snap_at: Option<Instant>,
    /// Monotonic host anchor for drift-free 120 Hz slot deadlines.
    host_origin: Option<Instant>,
    next_deadline_index: u64,
    in_flight: Option<ActiveJobState>,
    /// At most one hold slot on a miss before snapping to ordinary.
    held_slots_on_current_miss: u8,
    consecutive_misses: u32,
    recent_slot_misses: VecDeque<bool>,
    pressure_cooldown_fields: u32,
    /// Backoff latch preventing event-loop deadline spin if worker slot
    /// enqueue fails repeatedly; cleared on the next guest frame.
    enqueue_backoff_until_guest_frame: bool,
    last_inactive_reason: Option<String>,
    telemetry: MotionTelemetry,
}

impl Default for WindowMotionController {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowMotionController {
    pub(crate) fn new() -> Self {
        Self {
            planner: MotionPlanner::new(false, MotionGuardPolicy::v1()),
            capture_active: false,
            subframe_active: false,
            active_pair: None,
            deferred_current_pending: false,
            pending_snap_at: None,
            host_origin: None,
            next_deadline_index: 0,
            in_flight: None,
            held_slots_on_current_miss: 0,
            consecutive_misses: 0,
            recent_slot_misses: VecDeque::with_capacity(SLOT_PRESSURE_WINDOW),
            pressure_cooldown_fields: 0,
            enqueue_backoff_until_guest_frame: false,
            last_inactive_reason: Some("Off".to_owned()),
            telemetry: MotionTelemetry::default(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn telemetry(&self) -> &MotionTelemetry {
        &self.telemetry
    }

    pub(crate) fn is_subframe_active(&self) -> bool {
        self.subframe_active
    }

    pub(crate) fn inactive_reason(&self) -> Option<&str> {
        if self.subframe_active {
            None
        } else {
            self.last_inactive_reason.as_deref()
        }
    }

    /// Snapshot truthful UI state for the Couch Drawer `Visuals & Mods` tab.
    pub(crate) fn drawer_state(&self, video: &VideoConfig) -> fn64_ui::couch::SmoothMotionState<'_> {
        fn64_ui::couch::SmoothMotionState {
            enabled: video.effective_motion_interpolation().is_enabled(),
            active: self.subframe_active,
            inactive_reason: self.inactive_reason(),
            guest_frames: self.telemetry.guest_frames_presented,
            interpolated_subframes: self.telemetry.interior_subframes_submitted,
            distinct_scene_hz: self.telemetry.distinct_scene_hz,
        }
    }

    /// Reconcile live prerequisites and suspend gates against `geometry_control`.
    /// Whenever disabled or suspended, cancels capture, clears queued/in-flight
    /// motion work, invalidates epoch, and resets `SubframeInterpolationState`
    /// to `Inactive` so zero timer wakes fire.
    pub(crate) fn sync_context(
        &mut self,
        ctx: MotionContext,
        control: Option<&PresentationGeometryControl>,
    ) {
        if let Some(reason) = ctx.block_reason() {
            self.suspend_internal(reason, control, false);
            return;
        }
        if self.pressure_cooldown_fields > 0 {
            let reason = format!(
                "Suspended after deadline pressure ({} fields remaining)",
                self.pressure_cooldown_fields
            );
            self.suspend_internal(&reason, control, true);
            return;
        }
        // All V1 prerequisites and suspend guards are clear: arm capture & planner.
        if !self.capture_active {
            self.capture_active = true;
            self.planner.set_enabled(true);
            if let Some(ctrl) = control {
                ctrl.set_motion_capture_enabled(true);
            }
            self.last_inactive_reason = Some("Priming steady 3D cadence".to_owned());
        }
    }

    fn suspend_internal(
        &mut self,
        reason: &str,
        control: Option<&PresentationGeometryControl>,
        keep_cooldown: bool,
    ) {
        let was_active = self.capture_active
            || self.subframe_active
            || self.active_pair.is_some()
            || self.in_flight.is_some();
        self.capture_active = false;
        self.subframe_active = false;
        self.active_pair = None;
        self.deferred_current_pending = false;
        self.pending_snap_at = None;
        self.in_flight = None;
        self.host_origin = None;
        self.held_slots_on_current_miss = 0;
        if !keep_cooldown {
            self.pressure_cooldown_fields = 0;
            self.consecutive_misses = 0;
            self.recent_slot_misses.clear();
        }
        self.planner.set_enabled(false);
        self.last_inactive_reason = Some(reason.to_owned());
        if was_active {
            if let Some(ctrl) = control {
                ctrl.set_motion_capture_enabled(false);
                // Motion-only invalidation: cancel queued/ready motion slots
                // WITHOUT bumping ordinary-HD scene epoch or starving HD.
                let _ = ctrl.invalidate_motion();
                ctrl.set_subframe_interpolation_state(SubframeInterpolationState::Inactive);
            }
        }
    }

    /// Observe one completed ordinary guest frame delivered to the window.
    ///
    /// - Increments `guest_frames_presented` (strictly distinct from motion subframes).
    /// - Feeds `motion_pair` (sourced before the 1-field HD queue) into
    ///   `MotionPlanner` without stacking lag.
    /// - Returns [`GuestFramePresentAction::DeferCurrentForMonotonicInterpolation`]
    ///   when `(A, B)` is accepted on a clean game surface so `B` is NOT
    ///   flashed ahead of `A → B` subframes; returns
    ///   [`GuestFramePresentAction::PresentOrdinaryCurrent`] immediately on
    ///   Off, priming, cut/guard rejection, suspend, or active overlay/HUD.
    pub(crate) fn on_guest_frame(
        &mut self,
        now: Instant,
        stage_field: Option<&PresentedPostViField>,
        motion_pair: Option<MotionPairToken>,
        control: Option<&PresentationGeometryControl>,
        overlay_active: bool,
    ) -> GuestFramePresentAction {
        self.telemetry.guest_frames_presented =
            self.telemetry.guest_frames_presented.saturating_add(1);
        self.enqueue_backoff_until_guest_frame = false;
        self.pending_snap_at = None;

        if self.pressure_cooldown_fields > 0 {
            self.pressure_cooldown_fields -= 1;
            if self.pressure_cooldown_fields == 0 {
                self.consecutive_misses = 0;
                self.recent_slot_misses.clear();
            }
            return GuestFramePresentAction::PresentOrdinaryCurrent;
        }
        if !self.capture_active {
            return GuestFramePresentAction::PresentOrdinaryCurrent;
        }
        let _ = stage_field;

        let Some(token) = motion_pair else {
            // No verified HLE 3D provenance on this field (e.g. raw DPC / LLE / 2D).
            self.drop_active_pair("Unsupported scene (no proven HLE 3D pass)", control, false);
            return GuestFramePresentAction::PresentOrdinaryCurrent;
        };

        if let Some(ctrl) = control {
            if token.scene_epoch != ctrl.scene_epoch() {
                self.drop_active_pair("Scene epoch changed; re-priming", control, false);
                return GuestFramePresentAction::PresentOrdinaryCurrent;
            }
        }

        let Some(curr_sample) = token.samples.last().cloned() else {
            self.drop_active_pair("Awaiting verified 3D scene sample", control, false);
            return GuestFramePresentAction::PresentOrdinaryCurrent;
        };

        let outcome = self
            .planner
            .ingest_snapshot(Arc::clone(&curr_sample.snapshot));

        match outcome {
            PlannerIngestOutcome::BypassedDisabled => {
                self.drop_active_pair("Off", control, false);
                GuestFramePresentAction::PresentOrdinaryCurrent
            }
            PlannerIngestOutcome::PreservedActivePair { latest_overlay_rev } => {
                // HUD-only or duplicate VI field: preserve active pair and
                // update latest overlay revision without resetting origin.
                // If an overlay/toast is active, blit B immediately AND drop
                // the active pair so an expiring toast can never show A+x after B.
                if overlay_active {
                    self.drop_active_pair("Suspended while HUD overlay is active", control, false);
                    return GuestFramePresentAction::PresentOrdinaryCurrent;
                }
                if let Some(active) = self.active_pair.as_mut() {
                    active.curr_sample = curr_sample;
                    active.native_field = token.native_field;
                    let _ = latest_overlay_rev;
                    self.deferred_current_pending = true;
                    return GuestFramePresentAction::DeferCurrentForMonotonicInterpolation;
                }
                self.deferred_current_pending = false;
                GuestFramePresentAction::PresentOrdinaryCurrent
            }
            PlannerIngestOutcome::HoldCurrent { reason } => {
                self.drop_active_pair(describe_skip_reason(reason), control, false);
                GuestFramePresentAction::PresentOrdinaryCurrent
            }
            PlannerIngestOutcome::PrimingOrReset { reason } => {
                self.update_cadence_telemetry();
                self.drop_active_pair(describe_skip_reason(reason), control, false);
                GuestFramePresentAction::PresentOrdinaryCurrent
            }
            PlannerIngestOutcome::PairRejected { reason } => {
                self.telemetry.snaps_on_cut_or_guard =
                    self.telemetry.snaps_on_cut_or_guard.saturating_add(1);
                // Cuts and guard rejections bypass any hold immediately and
                // present whole-curr B right away. NEVER bump SceneEpoch or
                // wipe HLE passes here — MotionPlanner already reset its active
                // pair so ordinary HD stays un-starved and the next valid pair
                // re-locks cleanly!
                self.held_slots_on_current_miss = 0;
                self.drop_active_pair(describe_skip_reason(reason), control, false);
                GuestFramePresentAction::PresentOrdinaryCurrent
            }
            PlannerIngestOutcome::PairAccepted { .. } => {
                self.update_cadence_telemetry();
                let Some(pair) = self.planner.active_pair().cloned() else {
                    return GuestFramePresentAction::PresentOrdinaryCurrent;
                };
                let prev_sample = if token.samples.len() >= 2 {
                    Arc::clone(&token.samples[token.samples.len() - 2])
                } else {
                    self.drop_active_pair("Priming previous 3D view sample", control, false);
                    return GuestFramePresentAction::PresentOrdinaryCurrent;
                };
                let host_origin = *self.host_origin.get_or_insert(now);
                let host_now_ns = now.saturating_duration_since(host_origin).as_nanos() as u64;
                // Cached endpoints track the latest VI (including HUD-only repeats).
                // Only the planner retains the first VI of each distinct scene.
                let Some(timeline) = ActivePairTimeline::try_new(
                    pair.prev_snapshot().emulated_timestamp_ns,
                    pair.curr_snapshot().emulated_timestamp_ns,
                    host_now_ns,
                ) else {
                    self.drop_active_pair("Non-monotonic guest timestamp", control, false);
                    return GuestFramePresentAction::PresentOrdinaryCurrent;
                };
                // If a shell overlay/toast is active, blit B immediately and do
                // not keep an active pair (preventing A+x after B when the toast fades).
                if overlay_active {
                    self.drop_active_pair("Suspended while HUD overlay is active", control, false);
                    return GuestFramePresentAction::PresentOrdinaryCurrent;
                }
                // Anchor the next 120 Hz slot strictly after `now` without catch-up burst.
                self.next_deadline_index = next_slot_index_after(host_now_ns);
                self.in_flight = None;
                self.held_slots_on_current_miss = 0;
                self.deferred_current_pending = true;
                self.active_pair = Some(ActivePairState {
                    pair: Arc::new(pair),
                    prev_sample,
                    curr_sample,
                    native_field: token.native_field,
                    timeline,
                });
                if !self.subframe_active {
                    self.last_inactive_reason =
                        Some("Locked; awaiting first interior subframe".to_owned());
                }
                GuestFramePresentAction::DeferCurrentForMonotonicInterpolation
            }
        }
    }

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    pub(crate) fn in_flight_slot(&self) -> Option<MotionSlotKey> {
        self.in_flight.as_ref().map(|job| job.slot_key)
    }

    /// Pending-free next 120 Hz deadline for `WindowApp::handle_about_to_wait`.
    /// Returns `None` when disabled, suspended, backed off on enqueue failure,
    /// or stationary-held so the window sleeps with zero wasted wakes.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if !self.capture_active {
            return None;
        }
        if let Some(snap_at) = self.pending_snap_at {
            return Some(snap_at);
        }
        if self.enqueue_backoff_until_guest_frame {
            return None;
        }
        let active = self.active_pair.as_ref()?;
        let origin = self.host_origin?;
        let deadline_ns = slot_deadline_ns(self.next_deadline_index);
        if pair_sample_ns(&active.timeline, deadline_ns).is_none() {
            return if self.deferred_current_pending {
                Some(origin + Duration::from_nanos(deadline_ns))
            } else {
                None
            };
        }
        Some(origin + Duration::from_nanos(deadline_ns))
    }

    /// Drive slot submission (at most one slot ahead) and non-blocking takeoff
    /// at `now`. Called from `WindowApp::handle_about_to_wait` even when
    /// `self.pending.is_none()`.
    pub(crate) fn poll_deadline(
        &mut self,
        now: Instant,
        control: &PresentationGeometryControl,
        video: &VideoConfig,
    ) -> MotionDeadlineAction {
        if !self.capture_active {
            return MotionDeadlineAction::None;
        }
        if let Some(snap_at) = self.pending_snap_at {
            if now < snap_at {
                return MotionDeadlineAction::None;
            }
            self.pending_snap_at = None;
            self.drop_active_pair("Motion worker unavailable; snapped to current", Some(control), false);
            self.enqueue_backoff_until_guest_frame = true;
            return MotionDeadlineAction::SnapToOrdinary;
        }
        let Some(origin) = self.host_origin else {
            return MotionDeadlineAction::None;
        };
        if self.active_pair.is_none() {
            return MotionDeadlineAction::None;
        }

        // 1. If a job is already in flight and its deadline has arrived, check
        //    non-blockingly whether the worker finished it on time.
        if let Some(job) = self.in_flight.take() {
            if now < job.deadline {
                // Not due yet; keep waiting without spinning.
                self.in_flight = Some(job);
                return MotionDeadlineAction::None;
            }
            if let Some(result) = control.take_motion_slot(job.slot_key) {
                match result {
                    Ok(image) => {
                        self.record_slot_outcome(false);
                        self.held_slots_on_current_miss = 0;
                        if job.alpha.is_one() {
                            self.deferred_current_pending = false;
                        }
                        // Advance to the next strictly future slot (skip expired ticks, no burst).
                        let now_ns = now.saturating_duration_since(origin).as_nanos() as u64;
                        self.next_deadline_index = next_slot_index_after(now_ns);
                        // Pre-submit the next slot ahead immediately on the worker.
                        match self.try_enqueue_next_slot(control, video) {
                            EnqueueSlotOutcome::Enqueued => {}
                            EnqueueSlotOutcome::LateHold | EnqueueSlotOutcome::Failed(_) => {
                                if self.deferred_current_pending {
                                    // Guarantee deferred frame B is still presented at the next slot
                                    // rather than freezing on an interior subframe.
                                    self.pending_snap_at = Some(
                                        origin + Duration::from_nanos(slot_deadline_ns(self.next_deadline_index)),
                                    );
                                } else {
                                    self.enqueue_backoff_until_guest_frame = true;
                                }
                            }
                        }
                        return MotionDeadlineAction::PresentResident {
                            image,
                            alpha: job.alpha,
                        };
                    }
                    Err(refusal) => {
                        let reason = describe_render_refusal(&refusal);
                        self.record_slot_outcome(true);
                        self.drop_active_pair(&reason, Some(control), true);
                        return MotionDeadlineAction::SnapToOrdinary;
                    }
                }
            }
            // Missed deadline: hold last safe image for at most 1 slot, then snap.
            self.telemetry.missed_slots = self.telemetry.missed_slots.saturating_add(1);
            self.record_slot_outcome(true);
            let now_ns = now.saturating_duration_since(origin).as_nanos() as u64;
            self.next_deadline_index = next_slot_index_after(now_ns);
            if self.pressure_cooldown_fields > 0 {
                self.suspend_internal(
                    "Suspended after repeated deadline misses",
                    Some(control),
                    true,
                );
                return MotionDeadlineAction::SnapToOrdinary;
            }
            if self.held_slots_on_current_miss == 0 {
                self.held_slots_on_current_miss = 1;
                if let EnqueueSlotOutcome::Failed(reason) = self.try_enqueue_next_slot(control, video) {
                    self.drop_active_pair(reason, Some(control), false);
                    self.enqueue_backoff_until_guest_frame = true;
                    return MotionDeadlineAction::SnapToOrdinary;
                }
                return MotionDeadlineAction::HoldOneSlot;
            }
            self.drop_active_pair("Missed consecutive motion slot; snapped to current", Some(control), true);
            return MotionDeadlineAction::SnapToOrdinary;
        }

        // 2. No job in flight yet: enqueue the next slot ahead if still inside pair.
        match self.try_enqueue_next_slot(control, video) {
            EnqueueSlotOutcome::Enqueued => {}
            EnqueueSlotOutcome::LateHold => {
                if self.deferred_current_pending {
                    self.drop_active_pair("Pair interval elapsed; snapped to current", Some(control), false);
                    return MotionDeadlineAction::SnapToOrdinary;
                }
                return MotionDeadlineAction::None;
            }
            EnqueueSlotOutcome::Failed(reason) => {
                let had_deferred = self.deferred_current_pending;
                self.drop_active_pair(reason, Some(control), false);
                self.enqueue_backoff_until_guest_frame = true;
                return if had_deferred {
                    MotionDeadlineAction::SnapToOrdinary
                } else {
                    MotionDeadlineAction::None
                };
            }
        }
        // Check if an endpoint shortcut completed synchronously or immediately.
        if let Some(job) = self.in_flight.as_ref() {
            if now >= job.deadline {
                let job = self.in_flight.take().expect("checked is_some");
                if let Some(Ok(image)) = control.take_motion_slot(job.slot_key) {
                    self.record_slot_outcome(false);
                    if job.alpha.is_one() {
                        self.deferred_current_pending = false;
                    }
                    let now_ns = now.saturating_duration_since(origin).as_nanos() as u64;
                    self.next_deadline_index = next_slot_index_after(now_ns);
                    return MotionDeadlineAction::PresentResident {
                        image,
                        alpha: job.alpha,
                    };
                }
                self.in_flight = Some(job);
            }
        }
        MotionDeadlineAction::None
    }

    /// Record the outcome of presenting a ready motion subframe to the swapchain.
    /// Sets `SubframeInterpolationState::Active` ONLY after a real interior
    /// sample (`0 < alpha < 1`) is actually submitted.
    pub(crate) fn note_subframe_present_outcome(
        &mut self,
        alpha: RationalAlpha,
        submitted: bool,
        control: Option<&PresentationGeometryControl>,
    ) {
        if !submitted {
            self.telemetry.subframes_skipped_by_surface =
                self.telemetry.subframes_skipped_by_surface.saturating_add(1);
            return;
        }
        if alpha.is_interior() {
            self.telemetry.interior_subframes_submitted =
                self.telemetry.interior_subframes_submitted.saturating_add(1);
            if !self.subframe_active {
                self.subframe_active = true;
                self.last_inactive_reason = None;
                if let Some(ctrl) = control {
                    ctrl.set_subframe_interpolation_state(SubframeInterpolationState::Active);
                }
            }
        } else {
            self.telemetry.endpoint_subframes_submitted =
                self.telemetry.endpoint_subframes_submitted.saturating_add(1);
        }
    }

    fn try_enqueue_next_slot(
        &mut self,
        control: &PresentationGeometryControl,
        video: &VideoConfig,
    ) -> EnqueueSlotOutcome {
        let (Some(origin), Some(active)) = (self.host_origin, self.active_pair.as_mut()) else {
            return EnqueueSlotOutcome::LateHold;
        };
        let deadline_index = self.next_deadline_index;
        let deadline_ns = slot_deadline_ns(deadline_index);
        let Some(sample_ns) = pair_sample_ns(&active.timeline, deadline_ns) else {
            return EnqueueSlotOutcome::LateHold;
        };
        let Ok(alpha) = active.timeline.evaluate_deadline(sample_ns) else {
            return EnqueueSlotOutcome::Failed("Non-monotonic motion deadline");
        };
        let Some(scale) = video.effective_scale().geometry_scale() else {
            return EnqueueSlotOutcome::Failed("Requires 2× resolution");
        };
        let epoch = control.scene_epoch();
        if active.curr_sample.snapshot.epoch != epoch {
            return EnqueueSlotOutcome::Failed("Motion scene epoch changed");
        }
        let slot_key = MotionSlotKey {
            epoch,
            prev_seq: active.prev_sample.snapshot.task_seq,
            curr_seq: active.curr_sample.snapshot.task_seq,
            overlay_rev: OverlayRevision::new(active.curr_sample.snapshot.overlay_rev.get()),
            deadline_index,
        };
        let request = MotionSlotRequest {
            slot_key,
            pair: Arc::clone(&active.pair),
            prev_sample: Arc::clone(&active.prev_sample),
            curr_sample: Arc::clone(&active.curr_sample),
            endpoints: MotionEndpoints::WorkerCached {
                prev_key: MotionEndpointKey::Hle(active.prev_sample.write_generation),
                curr_key: MotionEndpointKey::Hle(active.curr_sample.write_generation),
            },
            native: active.native_field.share_native_field(),
            alpha,
            scale: match scale {
                PresentationGeometryScale::X2 => PresentationGeometryScale::X2,
                other => other,
            },
            msaa: match video.effective_msaa() {
                MsaaMode::Off => PresentationMsaa::Off,
                MsaaMode::X4 => PresentationMsaa::X4,
            },
            force_full_reconstruct: false,
        };
        if control.submit_motion_slot(request).is_ok() {
            self.in_flight = Some(ActiveJobState {
                slot_key,
                alpha,
                deadline: origin + Duration::from_nanos(deadline_ns),
            });
            EnqueueSlotOutcome::Enqueued
        } else {
            self.in_flight = None;
            EnqueueSlotOutcome::Failed("Motion worker unavailable")
        }
    }

    fn record_slot_outcome(&mut self, missed: bool) {
        if self.recent_slot_misses.len() == SLOT_PRESSURE_WINDOW {
            self.recent_slot_misses.pop_front();
        }
        self.recent_slot_misses.push_back(missed);
        if missed {
            self.consecutive_misses = self.consecutive_misses.saturating_add(1);
            let window_misses = self.recent_slot_misses.iter().filter(|&&m| m).count();
            if self.consecutive_misses >= PRESSURE_CONSECUTIVE_LIMIT
                || window_misses >= PRESSURE_WINDOW_LIMIT
            {
                self.pressure_cooldown_fields = PRESSURE_COOLDOWN_FIELDS;
                self.telemetry.pressure_suspends =
                    self.telemetry.pressure_suspends.saturating_add(1);
            }
        } else {
            self.consecutive_misses = 0;
        }
    }

    fn drop_active_pair(
        &mut self,
        reason: &str,
        control: Option<&PresentationGeometryControl>,
        invalidate_worker: bool,
    ) {
        self.active_pair = None;
        self.deferred_current_pending = false;
        self.pending_snap_at = None;
        self.in_flight = None;
        if self.subframe_active {
            self.subframe_active = false;
            if let Some(ctrl) = control {
                ctrl.set_subframe_interpolation_state(SubframeInterpolationState::Inactive);
            }
        }
        if invalidate_worker {
            if let Some(ctrl) = control {
                // Motion-only invalidation: never disturb ordinary-HD scene epoch.
                let _ = ctrl.invalidate_motion();
            }
        }
        self.last_inactive_reason = Some(reason.to_owned());
    }

    fn update_cadence_telemetry(&mut self) {
        match self.planner.cadence_state() {
            CadenceState::Locked {
                interval_duration_ns,
                ..
            } if interval_duration_ns > 0 => {
                let hz = (1_000_000_000.0 / (interval_duration_ns as f64)).round() as u16;
                self.telemetry.distinct_scene_hz = Some(hz.max(1));
                self.telemetry.active_delay_us =
                    Some((interval_duration_ns / 1_000).min(u64::from(u32::MAX)) as u32);
            }
            _ => {
                self.telemetry.distinct_scene_hz = None;
                self.telemetry.active_delay_us = None;
            }
        }
    }
}

// Guest cycle conversion truncates fractions of a nanosecond. Rounded host
// slots can therefore land 1 ns either side of the same scene boundary.
// Sample the exact endpoint without moving the wake or extrapolating.
fn pair_sample_ns(timeline: &ActivePairTimeline, deadline_ns: u64) -> Option<u64> {
    let end = timeline.host_origin_ns.saturating_add(timeline.interval_ns);
    if deadline_ns.abs_diff(end) <= 1 {
        Some(end)
    } else {
        (!timeline.is_late_hold(deadline_ns)).then_some(deadline_ns)
    }
}

/// Exact integer-rounded deadline in nanoseconds for 120 Hz slot `index`.
pub(crate) const fn slot_deadline_ns(index: u64) -> u64 {
    let num = (index as u128) * 1_000_000_000 + (HOST_HZ_120 as u128) / 2;
    (num / (HOST_HZ_120 as u128)) as u64
}

/// Smallest 120 Hz slot index whose rounded `slot_deadline_ns(idx)` is
/// strictly greater than `now_ns` (prevents zero-delay re-arming when
/// `now_ns == slot_deadline_ns(k)`).
pub(crate) const fn next_slot_index_after(now_ns: u64) -> u64 {
    let half = (HOST_HZ_120 as u128) / 2;
    let numer = ((now_ns as u128) + 1) * (HOST_HZ_120 as u128) - half + 999_999_999;
    (numer / 1_000_000_000) as u64
}

fn describe_skip_reason(reason: InterpSkipReason) -> &'static str {
    match reason {
        InterpSkipReason::MotionDisabled => "Off",
        InterpSkipReason::CadenceNotLocked => "Priming steady 3D cadence",
        InterpSkipReason::StationarySceneHold => "Holding stationary scene",
        InterpSkipReason::ExplicitCut => "Camera cut detected",
        InterpSkipReason::CameraRotationExceeded => "Camera turn exceeded guard limit",
        InterpSkipReason::ModelRotationExceeded => "Object turn exceeded guard limit",
        InterpSkipReason::CameraTranslationExceeded => "Camera jump exceeded guard limit",
        InterpSkipReason::ProjectedAnchorTravelExceeded => "Screen travel exceeded guard limit",
        InterpSkipReason::LongFieldInterval => "Long interval between scene updates",
        InterpSkipReason::NonFiniteInput
        | InterpSkipReason::SingularMatrix
        | InterpSkipReason::LowBasisDeterminant
        | InterpSkipReason::NegativeDeterminantReflection
        | InterpSkipReason::ParityOrSignFlip
        | InterpSkipReason::ScaleRatioExceeded
        | InterpSkipReason::TrsResidualExceeded
        | InterpSkipReason::ShearedMatrix
        | InterpSkipReason::UnstableNearPiRotation
        | InterpSkipReason::MvpFactorizationMismatch
        | InterpSkipReason::DrawViewMatrixMismatch => "Unsupported matrix transform",
        InterpSkipReason::ProjectionChanged
        | InterpSkipReason::ProjectionKindMismatch
        | InterpSkipReason::PerspectiveDistortionOrOpaqueProduct => {
            "Projection change or non-perspective scene"
        }
        InterpSkipReason::ViewportOrScissorChanged | InterpSkipReason::LayoutOrFormatChanged => {
            "Viewport or layout changed"
        }
        InterpSkipReason::ClipWTooSmall
        | InterpSkipReason::FrustumPlaneCrossing
        | InterpSkipReason::WindingFlip
        | InterpSkipReason::DegenerateIntermediate => "Clipped or degenerate 3D geometry",
        InterpSkipReason::ParentHierarchyUnsupported
        | InterpSkipReason::MeshTopologyOrVertexChanged
        | InterpSkipReason::CacheSlotOverwriteWithoutLineage
        | InterpSkipReason::UnmatchedDraw
        | InterpSkipReason::AmbiguousDuplicateDrawKey
        | InterpSkipReason::DrawOrderChangedWithoutProof
        | InterpSkipReason::MatchRatioBelowThreshold
        | InterpSkipReason::BillboardDraw => "Dynamic or ambiguous 3D mesh",
        InterpSkipReason::UnsupportedSurfaceFeature => {
            "Unsupported surface shading (V1 flat opaque only)"
        }
        InterpSkipReason::ProtectedOverlayHazard
        | InterpSkipReason::MissingClearSeedOrPreviousFrameDep
        | InterpSkipReason::DepthRegimeUnsupportedOrChanged
        | InterpSkipReason::FramebufferFeedbackOrReadAfterWrite => {
            "Unsafe HUD, depth, or feedback pass"
        }
        InterpSkipReason::InterlacedFieldDeclined => "Interlaced video mode",
        InterpSkipReason::OrdinalGap | InterpSkipReason::NonMonotonicTimestamp => {
            "Variable or irregular frame pacing"
        }
        InterpSkipReason::StaleEpochOrSettingsChanged => "Settings or epoch changed",
        InterpSkipReason::CaptureBudgetExceeded => "Scene exceeded provenance capture budget",
        InterpSkipReason::FallbackOrLleOccurred => "LLE or fallback path active",
        InterpSkipReason::RollbackOrDeviceReset => "State load or device reset occurred",
        InterpSkipReason::UcodeFamilyChanged => "Microcode family changed",
    }
}

fn describe_render_refusal(refusal: &MotionRenderRefusal) -> String {
    match refusal {
        MotionRenderRefusal::AttachmentBudgetExceeded { .. } => {
            "Attachment VRAM budget (384 MiB) reached".to_owned()
        }
        MotionRenderRefusal::AuxBudgetExceeded { .. } => {
            "Auxiliary VRAM budget (64 MiB) reached".to_owned()
        }
        MotionRenderRefusal::ComposePoolBusy => "Compose texture pool busy".to_owned(),
        MotionRenderRefusal::StatusRingBusy => "GPU status ring busy".to_owned(),
        MotionRenderRefusal::AdapterLimitExceeded => "Adapter texture limit exceeded".to_owned(),
        MotionRenderRefusal::UnsupportedScaleOrMode => "Unsupported scale or MSAA mode".to_owned(),
        MotionRenderRefusal::UnsafeOverlayOrMissingSeed => {
            "Unsafe HUD overlay or missing clear seed".to_owned()
        }
        MotionRenderRefusal::PlannerRejected(reason) => describe_skip_reason(*reason).to_owned(),
        MotionRenderRefusal::EndpointUnavailable => "HD endpoint image unavailable".to_owned(),
        MotionRenderRefusal::StaleEpoch => "Stale scene epoch".to_owned(),
        MotionRenderRefusal::GpuRenderFailed(msg) => format!("GPU render failed: {msg}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eligible_ctx() -> MotionContext {
        MotionContext {
            motion_setting: MotionInterpolation::Guarded3d,
            frame_rate: FrameRateTarget::Hz120,
            scale: ResolvedScale::X2,
            upscale_style: UpscaleStyle::CrispHd,
            msaa: MsaaMode::Off,
            has_wgpu_geometry: true,
            has_shared_device: true,
            overlay_open: false,
            drawer_visible: false,
            surface_occluded: false,
            netplay_active: false,
            fast_forward_active: false,
            needs_every_presentation: false,
        }
    }

    #[test]
    fn v1_prerequisites_and_suspend_reasons_are_truthful_without_rewriting_settings() {
        assert_eq!(eligible_ctx().block_reason(), None);

        let mut off = eligible_ctx();
        off.motion_setting = MotionInterpolation::Off;
        assert_eq!(off.block_reason(), Some("Off"));

        let mut hz60 = eligible_ctx();
        hz60.frame_rate = FrameRateTarget::Hz60;
        assert!(hz60.block_reason().unwrap().contains("Requires 120 Hz"));

        let mut scale4 = eligible_ctx();
        scale4.scale = ResolvedScale::X4;
        assert!(scale4.block_reason().unwrap().contains("Requires 2×"));

        let mut native_match = eligible_ctx();
        native_match.upscale_style = UpscaleStyle::NativeMatch;
        assert!(native_match
            .block_reason()
            .unwrap()
            .contains("Crisp HD (Direct)"));

        let mut msaa4 = eligible_ctx();
        msaa4.msaa = MsaaMode::X4;
        assert!(msaa4.block_reason().unwrap().contains("Requires MSAA Off"));

        for (label, mutate) in [
            ("overlay", Box::new(|c: &mut MotionContext| c.overlay_open = true) as Box<dyn FnOnce(&mut MotionContext)>),
            ("drawer", Box::new(|c: &mut MotionContext| c.drawer_visible = true)),
            ("occluded", Box::new(|c: &mut MotionContext| c.surface_occluded = true)),
            ("netplay", Box::new(|c: &mut MotionContext| c.netplay_active = true)),
            ("fast_forward", Box::new(|c: &mut MotionContext| c.fast_forward_active = true)),
            ("diagnostic", Box::new(|c: &mut MotionContext| c.needs_every_presentation = true)),
        ] {
            let mut c = eligible_ctx();
            mutate(&mut c);
            assert!(
                c.block_reason().unwrap().contains("Suspended"),
                "{label} must automatically suspend smooth 3D motion"
            );
        }
    }

    #[test]
    fn suspend_and_off_cancel_capture_invalidate_epoch_and_clear_subframe_active() {
        let control = PresentationGeometryControl::default();
        let mut ctrl = WindowMotionController::new();
        ctrl.sync_context(eligible_ctx(), Some(&control));
        assert!(control.motion_capture_enabled());
        assert!(!ctrl.is_subframe_active(), "must NOT be active before interior submit");

        // Only interior alpha (0 < alpha < 1) marks SubframeInterpolationState::Active!
        ctrl.note_subframe_present_outcome(RationalAlpha::ONE, true, Some(&control));
        assert!(!ctrl.is_subframe_active());
        ctrl.note_subframe_present_outcome(RationalAlpha::try_new(1, 2).unwrap(), false, Some(&control));
        assert!(!ctrl.is_subframe_active(), "skipped surface present must not mark active");
        ctrl.note_subframe_present_outcome(RationalAlpha::try_new(1, 2).unwrap(), true, Some(&control));
        assert!(ctrl.is_subframe_active());
        assert_eq!(ctrl.telemetry().interior_subframes_submitted, 1);
        assert_eq!(ctrl.telemetry().endpoint_subframes_submitted, 1);
        assert_eq!(ctrl.telemetry().guest_frames_presented, 0);

        // Opening the drawer immediately suspends capture, bumps epoch, and clears active state.
        let epoch_before = control.scene_epoch();
        let mut drawer = eligible_ctx();
        drawer.drawer_visible = true;
        ctrl.sync_context(drawer, Some(&control));
        assert!(!control.motion_capture_enabled());
        assert!(!ctrl.is_subframe_active());
        assert_ne!(control.scene_epoch(), epoch_before);
        assert!(ctrl.next_deadline().is_none());
        assert!(ctrl.inactive_reason().unwrap().contains("drawer"));
    }

    #[test]
    fn pressure_cooldown_triggers_on_two_consecutive_or_three_in_120_and_recovers_after_120_fields() {
        let mut ctrl = WindowMotionController::new();
        // 2 consecutive misses -> 120-field cooldown.
        ctrl.record_slot_outcome(true);
        assert_eq!(ctrl.pressure_cooldown_fields, 0);
        ctrl.record_slot_outcome(true);
        assert_eq!(ctrl.pressure_cooldown_fields, PRESSURE_COOLDOWN_FIELDS);
        assert_eq!(ctrl.telemetry().pressure_suspends, 1);

        // 120 completed guest fields clear the cooldown.
        let now = Instant::now();
        for _ in 0..PRESSURE_COOLDOWN_FIELDS {
            let _ = ctrl.on_guest_frame(now, None, None, None, false);
        }
        assert_eq!(ctrl.pressure_cooldown_fields, 0);
        assert_eq!(
            ctrl.telemetry().guest_frames_presented,
            u64::from(PRESSURE_COOLDOWN_FIELDS)
        );

        // 3 non-consecutive misses inside 120 slots -> also triggers cooldown!
        ctrl.record_slot_outcome(true);
        ctrl.record_slot_outcome(false);
        ctrl.record_slot_outcome(true);
        ctrl.record_slot_outcome(false);
        assert_eq!(ctrl.pressure_cooldown_fields, 0);
        ctrl.record_slot_outcome(true);
        assert_eq!(ctrl.pressure_cooldown_fields, PRESSURE_COOLDOWN_FIELDS);
        assert_eq!(ctrl.telemetry().pressure_suspends, 2);
    }

    #[test]
    fn quantized_scene_endpoint_only_absorbs_one_nanosecond() {
        let timeline = ActivePairTimeline::try_new(0, 16_666_666, 50_000_000).unwrap();
        let end = 66_666_666;
        assert_eq!(pair_sample_ns(&timeline, end - 2), Some(end - 2));
        assert_eq!(pair_sample_ns(&timeline, end - 1), Some(end));
        assert_eq!(pair_sample_ns(&timeline, slot_deadline_ns(8)), Some(end));
        assert_eq!(pair_sample_ns(&timeline, end + 2), None);
    }

    #[test]
    fn slot_deadlines_advance_strictly_at_120hz_with_zero_burst() {
        assert_eq!(slot_deadline_ns(0), 0);
        assert_eq!(slot_deadline_ns(1), 8_333_333);
        assert_eq!(slot_deadline_ns(120), 1_000_000_000);
        assert_eq!(next_slot_index_after(0), 1);
        assert_eq!(next_slot_index_after(8_333_332), 1);
        assert_eq!(next_slot_index_after(8_333_333), 2);
        assert_eq!(next_slot_index_after(25_000_000), 4);
        for t in [0u64, 1, 8_333_332, 8_333_333, 8_333_334, 16_666_666, 25_000_000, 999_999_999] {
            let next_idx = next_slot_index_after(t);
            assert!(
                slot_deadline_ns(next_idx) > t,
                "next deadline for {t}ns must be strictly greater than {t}ns"
            );
            assert!(
                slot_deadline_ns(next_idx - 1) <= t,
                "previous deadline for {t}ns must be <= {t}ns"
            );
        }
    }

    fn synthetic_sample(
        epoch: fn64_render_wgpu::interpolation::SceneEpoch,
        seq: u64,
        ordinal: u64,
        ts_ns: u64,
        tx: f32,
        explicit_cut: bool,
    ) -> Arc<HleViewSample> {
        use fn64_render_wgpu::hle::KnownGraphicsUcode;
        use fn64_render_wgpu::interpolation::{
            CameraKey, CapturedDrawRecord, DepthRegime, DrawSurfaceFlags, DrawTransformId,
            FramePassFlags, FrameSnapshot, LocalVertex, Mat4, MatrixStackRole, ProjectionKind,
            RawS15_16Matrix, RetraceOrdinal, ScissorRect, TaskSeq, TransformFactorization,
            TriangleWinding, Vec4, ViStandard, ViSwapCount, ViewId, ViewportBounds,
        };
        use fn64_render_wgpu::{ImageFormat, PixelSize};

        let proj = Mat4::from_rows([
            Vec4::new(1.0, 0.0, 0.0, 0.0),
            Vec4::new(0.0, 1.333_333_4, 0.0, 0.0),
            Vec4::new(0.0, 0.0, -1.020_202, -2.020_202),
            Vec4::new(0.0, 0.0, -1.0, 0.0),
        ]);
        let view = Mat4::from_rows([
            Vec4::new(1.0, 0.0, 0.0, 0.0),
            Vec4::new(0.0, 1.0, 0.0, 0.0),
            Vec4::new(0.0, 0.0, 1.0, 0.0),
            Vec4::new(0.0, 0.0, 0.0, 1.0),
        ]);
        let model = Mat4::from_rows([
            Vec4::new(1.0, 0.0, 0.0, tx),
            Vec4::new(0.0, 1.0, 0.0, 0.0),
            Vec4::new(0.0, 0.0, 1.0, -5.0),
            Vec4::new(0.0, 0.0, 0.0, 1.0),
        ]);
        let raw = RawS15_16Matrix::from_column_mat4(model);
        let q_model = raw.to_column_mat4();
        let verts = vec![
            LocalVertex {
                position: [-1, -1, 0],
                st: [0, 0],
                rgba_or_normal: [240, 40, 40, 255],
            },
            LocalVertex {
                position: [1, -1, 0],
                st: [0, 0],
                rgba_or_normal: [240, 40, 40, 255],
            },
            LocalVertex {
                position: [0, 1, 0],
                st: [0, 0],
                rgba_or_normal: [240, 40, 40, 255],
            },
        ];
        let tris = vec![[0, 1, 2]];
        let id = DrawTransformId::from_geometry(
            0x8001_0000,
            MatrixStackRole::ModelFromView,
            &verts,
            &tris,
            TriangleWinding::Ccw,
            0x1111_2222,
            1,
        );
        let draw = CapturedDrawRecord {
            id,
            draw_order: 0,
            parent_id: None,
            transform: TransformFactorization::Separated {
                projection: proj,
                view,
                model: q_model,
                captured_mvp: None,
            },
            raw_matrix_bits: Some(raw),
            local_vertices: verts,
            local_triangles: tris,
            surface: DrawSurfaceFlags::v1_safe_opaque(),
            is_protected_overlay: false,
        };
        let mut flags = FramePassFlags::v1_clean();
        flags.explicit_cut = explicit_cut;
        let snapshot = Arc::new(FrameSnapshot {
            task_seq: TaskSeq::new(seq),
            epoch,
            retrace_ordinal: RetraceOrdinal::new(ordinal),
            emulated_timestamp_ns: ts_ns,
            vi_swap_count: ViSwapCount::new(seq),
            vi_standard: ViStandard::Ntsc60,
            overlay_rev: OverlayRevision::new(1),
            camera_key: CameraKey {
                ucode_family: KnownGraphicsUcode::F3dEx2,
                view_id: ViewId::PRIMARY,
                width: 320,
                height: 240,
                image_format: ImageFormat::Rgba,
                pixel_size: PixelSize::Bits16,
                viewport: ViewportBounds::from_pixels(160, 120, 160, 120),
                scissor: ScissorRect::from_pixels(0, 0, 320, 240),
                projection_kind: ProjectionKind::Perspective,
                depth_regime: DepthRegime::FreshClearedZBuffer { clear_value: 0xfffc },
                pass_clear_signature: 0x1234_5678,
            },
            physical_color_addr: 0x0010_0000,
            camera_view: Some(view),
            camera_projection: proj,
            draws: vec![draw],
            overlay_draws_count: 1,
            flags,
            estimated_metadata_bytes: 1024,
        });
        Arc::new(HleViewSample::synthetic_from_snapshot(seq, snapshot))
    }

    fn dummy_native_field(seed: u64) -> PresentedPostViField {
        let mut regs = [0u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        regs[0] = 2 | (3 << 8);
        regs[1] = 0x0010_0000;
        regs[2] = 320;
        regs[6] = 525;
        regs[9] = 320;
        regs[10] = 480;
        regs[12] = u32::from(fn64_render::ViScaleAxis::ONE);
        regs[13] = u32::from(fn64_render::ViScaleAxis::ONE);
        PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
                noise_seed: seed,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(regs),
                ),
                ..Default::default()
            },
            320,
            240,
            vec![0; 320 * 240 * 4],
        )
        .unwrap()
    }

    /// Verify that `PairRejected` (camera cut) does NOT bump ordinary-HD
    /// `ordinary_scene_epoch()` or starve HD, and the very next steady pair
    /// re-locks cleanly to `Active`.
    #[test]
    fn pair_rejected_cut_does_not_invalidate_ordinary_hd_and_relocks_cleanly() {
        let control = PresentationGeometryControl::default();
        let mut ctrl = WindowMotionController::new();
        let hd_epoch_initial = control.ordinary_scene_epoch();
        ctrl.sync_context(eligible_ctx(), Some(&control));
        assert_eq!(
            control.ordinary_scene_epoch(),
            hd_epoch_initial,
            "enabling motion capture must never bump ordinary HD epoch"
        );
        let epoch = control.scene_epoch();
        let t0 = Instant::now();
        let step_ns = 16_666_667u64; // 60 Hz (adjacent VI ordinals 1, 2, 3, 4, ...)

        let s1 = synthetic_sample(epoch, 1, 1, step_ns, 0.0, false);
        let s2 = synthetic_sample(epoch, 2, 2, step_ns * 2, 0.05, false);
        let s3 = synthetic_sample(epoch, 3, 3, step_ns * 3, 0.10, false);
        let s4 = synthetic_sample(epoch, 4, 4, step_ns * 4, 0.15, false);

        for (i, pair) in [
            vec![Arc::clone(&s1)],
            vec![Arc::clone(&s1), Arc::clone(&s2)],
            vec![Arc::clone(&s2), Arc::clone(&s3)],
        ]
        .into_iter()
        .enumerate()
        {
            let _ = ctrl.on_guest_frame(
                t0 + Duration::from_nanos(step_ns * i as u64),
                None,
                Some(MotionPairToken {
                    scene_epoch: epoch,
                    native_field: dummy_native_field(i as u64 + 1),
                    samples: pair,
                }),
                Some(&control),
                false,
            );
        }
        let act_locked = ctrl.on_guest_frame(
            t0 + Duration::from_nanos(step_ns * 3),
            None,
            Some(MotionPairToken {
                scene_epoch: epoch,
                native_field: dummy_native_field(4),
                samples: vec![Arc::clone(&s3), Arc::clone(&s4)],
            }),
            Some(&control),
            false,
        );
        assert_eq!(
            act_locked,
            GuestFramePresentAction::DeferCurrentForMonotonicInterpolation,
            "locked pair (s3, s4) must defer s4 for monotonic interpolation"
        );
        ctrl.note_subframe_present_outcome(
            RationalAlpha::try_new(1, 2).unwrap(),
            true,
            Some(&control),
        );
        assert!(ctrl.is_subframe_active());

        // Camera cut arrives (PairRejected): must immediately present current,
        // NOT bump ordinary HD epoch, NOT bump motion epoch, and leave capture armed.
        let s_cut = synthetic_sample(epoch, 5, 5, step_ns * 5, 0.20, true);
        let act_cut = ctrl.on_guest_frame(
            t0 + Duration::from_nanos(step_ns * 4),
            None,
            Some(MotionPairToken {
                scene_epoch: epoch,
                native_field: dummy_native_field(5),
                samples: vec![Arc::clone(&s4), Arc::clone(&s_cut)],
            }),
            Some(&control),
            false,
        );
        assert_eq!(act_cut, GuestFramePresentAction::PresentOrdinaryCurrent);
        assert!(!ctrl.is_subframe_active());
        assert_eq!(
            control.ordinary_scene_epoch(),
            hd_epoch_initial,
            "PairRejected MUST NOT bump ordinary HD scene epoch"
        );
        assert_eq!(
            control.scene_epoch(),
            epoch,
            "PairRejected MUST NOT thrash motion epoch into an infinite reset loop"
        );
        assert!(control.motion_capture_enabled());

        // Subsequent steady fields re-acquire lock cleanly without any epoch mismatch!
        let s6 = synthetic_sample(epoch, 6, 6, step_ns * 6, 0.25, false);
        let s7 = synthetic_sample(epoch, 7, 7, step_ns * 7, 0.30, false);
        let s8 = synthetic_sample(epoch, 8, 8, step_ns * 8, 0.35, false);
        let s9 = synthetic_sample(epoch, 9, 9, step_ns * 9, 0.40, false);
        let mut relocked = false;
        for (i, pair) in [
            vec![Arc::clone(&s_cut), Arc::clone(&s6)],
            vec![Arc::clone(&s6), Arc::clone(&s7)],
            vec![Arc::clone(&s7), Arc::clone(&s8)],
            vec![Arc::clone(&s8), Arc::clone(&s9)],
        ]
        .into_iter()
        .enumerate()
        {
            let act = ctrl.on_guest_frame(
                t0 + Duration::from_nanos(step_ns * (5 + i as u64)),
                None,
                Some(MotionPairToken {
                    scene_epoch: epoch,
                    native_field: dummy_native_field(6 + i as u64),
                    samples: pair,
                }),
                Some(&control),
                false,
            );
            if act == GuestFramePresentAction::DeferCurrentForMonotonicInterpolation {
                relocked = true;
            }
        }
        assert!(relocked, "steady pairs after cut MUST re-lock cleanly");
        ctrl.note_subframe_present_outcome(
            RationalAlpha::try_new(1, 2).unwrap(),
            true,
            Some(&control),
        );
        assert!(ctrl.is_subframe_active());
    }

    #[test]
    fn duplicate_vi_timing_uses_distinct_scene_origins_for_the_pair() {
        for stride in [2, 3] {
            let control = PresentationGeometryControl::default();
            let mut ctrl = WindowMotionController::new();
            ctrl.sync_context(eligible_ctx(), Some(&control));
            let epoch = control.scene_epoch();
            let start = Instant::now();
            let mut samples = Vec::new();
            let step = 16_666_667;
            for field in 0..=3 * stride {
                let scene = field / stride;
                let sample = synthetic_sample(
                    epoch,
                    scene + 1,
                    field + 1,
                    field * step,
                    scene as f32 * 0.05,
                    false,
                );
                if field % stride != 0 {
                    samples.pop();
                }
                samples.push(sample);
                if samples.len() > 2 {
                    samples.remove(0);
                }
                ctrl.on_guest_frame(
                    start + Duration::from_nanos(field * step),
                    None,
                    Some(MotionPairToken {
                        scene_epoch: epoch,
                        native_field: dummy_native_field(field + 1),
                        samples: samples.clone(),
                    }),
                    Some(&control),
                    false,
                );
            }
            let active = ctrl.active_pair.unwrap();
            assert_eq!(active.timeline.interval_ns, stride * step);
            assert_eq!(
                active.prev_sample.snapshot.emulated_timestamp_ns,
                (3 * stride - 1) * step
            );
        }
    }

    /// Verify monotonic presentation order (deferring frame B while locked so
    /// A→B subframes advance strictly monotonically), immediate `SnapToOrdinary`
    /// when slot enqueue fails with deferred frame B outstanding, and dropping
    /// active pair whenever an overlay/toast presents B immediately.
    #[test]
    fn monotonic_presentation_order_defers_frame_b_and_snaps_on_enqueue_failure_or_overlay() {
        let control = PresentationGeometryControl::default();
        let mut ctrl = WindowMotionController::new();
        ctrl.sync_context(eligible_ctx(), Some(&control));
        let epoch = control.scene_epoch();
        let t0 = Instant::now();
        let step_ns = 16_666_667u64;

        let s1 = synthetic_sample(epoch, 1, 1, step_ns, 0.0, false);
        let s2 = synthetic_sample(epoch, 2, 2, step_ns * 2, 0.05, false);
        let s3 = synthetic_sample(epoch, 3, 3, step_ns * 3, 0.10, false);
        let s4 = synthetic_sample(epoch, 4, 4, step_ns * 4, 0.15, false);

        // Priming fields present ordinarily right away.
        for (i, pair) in [
            vec![Arc::clone(&s1)],
            vec![Arc::clone(&s1), Arc::clone(&s2)],
            vec![Arc::clone(&s2), Arc::clone(&s3)],
        ]
        .into_iter()
        .enumerate()
        {
            let act = ctrl.on_guest_frame(
                t0 + Duration::from_nanos(step_ns * i as u64),
                None,
                Some(MotionPairToken {
                    scene_epoch: epoch,
                    native_field: dummy_native_field(i as u64 + 1),
                    samples: pair,
                }),
                Some(&control),
                false,
            );
            assert_eq!(act, GuestFramePresentAction::PresentOrdinaryCurrent);
        }

        // Pair (s3, s4) accepted -> B (s4) is DEFERRED so A (s3) stays visible
        // while 120 Hz slots evaluate strictly monotonically (0 < alpha <= 1).
        let act = ctrl.on_guest_frame(
            t0 + Duration::from_nanos(step_ns * 3),
            None,
            Some(MotionPairToken {
                scene_epoch: epoch,
                native_field: dummy_native_field(4),
                samples: vec![Arc::clone(&s3), Arc::clone(&s4)],
            }),
            Some(&control),
            false,
        );
        assert_eq!(
            act,
            GuestFramePresentAction::DeferCurrentForMonotonicInterpolation
        );
        assert!(ctrl.next_deadline().is_some());

        // Evaluate the active pair timeline across 2 120 Hz slots inside the 60 Hz interval: strictly monotonic.
        {
            let active = ctrl.active_pair.as_mut().expect("active pair");
            let base_idx = ctrl.next_deadline_index;
            let mut prev_alpha = 0.0f64;
            for offset in 0..2u64 {
                let a = active
                    .timeline
                    .evaluate_deadline(slot_deadline_ns(base_idx + offset))
                    .expect("valid deadline");
                let af = a.to_f64();
                assert!(
                    af > prev_alpha && af <= 1.0,
                    "alpha must advance strictly monotonically (slot +{offset}: {af} vs {prev_alpha})"
                );
                prev_alpha = af;
            }
        }

        // Enqueue failure while frame B is deferred MUST immediately drop the
        // active pair, clear deferred state, return `SnapToOrdinary` so `window.rs`
        // blits B right away, and back off `next_deadline()` to `None` (zero spin).
        let mut video_1x = VideoConfig::default();
        video_1x.resolution_override = Some(crate::video_config::RenderResolution::Native);
        let snap = ctrl.poll_deadline(t0 + Duration::from_nanos(step_ns * 3), &control, &video_1x);
        assert!(
            matches!(snap, MotionDeadlineAction::SnapToOrdinary),
            "enqueue failure with deferred B must return SnapToOrdinary immediately"
        );
        assert!(ctrl.active_pair.is_none());
        assert!(!ctrl.deferred_current_pending);
        assert!(
            ctrl.next_deadline().is_none(),
            "failed slot enqueue must back off next_deadline() until next guest frame"
        );

        // When overlay/toast is active on arrival, present B immediately AND drop
        // active_pair so an expiring toast can never later emit A+x after B.
        let s5 = synthetic_sample(epoch, 5, 5, step_ns * 5, 0.20, false);
        let act_overlay = ctrl.on_guest_frame(
            t0 + Duration::from_nanos(step_ns * 4),
            None,
            Some(MotionPairToken {
                scene_epoch: epoch,
                native_field: dummy_native_field(5),
                samples: vec![Arc::clone(&s4), Arc::clone(&s5)],
            }),
            Some(&control),
            true,
        );
        assert_eq!(act_overlay, GuestFramePresentAction::PresentOrdinaryCurrent);
        assert!(
            ctrl.active_pair.is_none() && ctrl.next_deadline().is_none(),
            "active overlay blit of B must drop active_pair so expiring toast cannot rewind to A+x"
        );

        // Also test PreservedActivePair while overlay becomes active mid-pair:
        let s6 = synthetic_sample(epoch, 6, 6, step_ns * 6, 0.25, false);
        let act_lock = ctrl.on_guest_frame(
            t0 + Duration::from_nanos(step_ns * 5),
            None,
            Some(MotionPairToken {
                scene_epoch: epoch,
                native_field: dummy_native_field(6),
                samples: vec![Arc::clone(&s5), Arc::clone(&s6)],
            }),
            Some(&control),
            false,
        );
        assert_eq!(
            act_lock,
            GuestFramePresentAction::DeferCurrentForMonotonicInterpolation
        );
        let act_dup_overlay = ctrl.on_guest_frame(
            t0 + Duration::from_nanos(step_ns * 6),
            None,
            Some(MotionPairToken {
                scene_epoch: epoch,
                native_field: dummy_native_field(7),
                samples: vec![Arc::clone(&s5), Arc::clone(&s6)],
            }),
            Some(&control),
            true,
        );
        assert_eq!(
            act_dup_overlay,
            GuestFramePresentAction::PresentOrdinaryCurrent
        );
        assert!(
            ctrl.active_pair.is_none() && ctrl.next_deadline().is_none(),
            "PreservedActivePair with active overlay must drop active_pair so expiring toast cannot emit A+x after B"
        );
    }
}

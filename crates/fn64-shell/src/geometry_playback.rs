//! Bounded playout for optional GPU fields. The producer and the window advance independently.
use crate::stack::ScaleFallbackReason;
use crate::video_config::CameraAspect;
use fn64_render::{PresentationGeometryUnavailable, PresentedPostViField};
use fn64_render_wgpu::{GeometryTraceSelect, PresentationGeometryControl};

pub(crate) const MAX_LAG_FIELDS: usize = 1;
/// Rolling window of unique guest fields tracked for HD coverage share (~2 s at 60 Hz).
pub const HD_COVERAGE_WINDOW: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldHdOutcome {
    /// Unique guest field presented on time at the requested enhanced scale.
    Enhanced,
    /// Unique guest field refused or missed (unavailable, rejected, timed out).
    Refused,
    /// Unique guest field held at 1× by priming, recovery backoff, resync, or
    /// shell suppression (diagnostic / non-wgpu).
    Suppressed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdCoverageSnapshot {
    pub total_fields: u16,
    pub enhanced_fields: u16,
    pub refused_fields: u16,
    pub suppressed_fields: u16,
}

impl HdCoverageSnapshot {
    #[cfg(test)]
    pub const fn hd_share_percent(self) -> Option<u8> {
        if self.total_fields == 0 {
            None
        } else {
            Some(
                ((self.enhanced_fields as u32 * 100 + self.total_fields as u32 / 2)
                    / self.total_fields as u32) as u8,
            )
        }
    }

    #[cfg(any(fn64_game_linked, fn64_runtime_rom))]
    pub const fn as_ui(self) -> fn64_ui::couch::HdCoverageStats {
        fn64_ui::couch::HdCoverageStats {
            total_fields: self.total_fields,
            enhanced_fields: self.enhanced_fields,
            refused_fields: self.refused_fields,
            suppressed_fields: self.suppressed_fields,
        }
    }
}

struct RollingHdCoverage {
    ring: [FieldHdOutcome; HD_COVERAGE_WINDOW],
    next: usize,
    filled: usize,
    enhanced: u16,
    refused: u16,
    suppressed: u16,
    last_recorded_tick: Option<u64>,
}

impl Default for RollingHdCoverage {
    fn default() -> Self {
        Self {
            ring: [FieldHdOutcome::Suppressed; HD_COVERAGE_WINDOW],
            next: 0,
            filled: 0,
            enhanced: 0,
            refused: 0,
            suppressed: 0,
            last_recorded_tick: None,
        }
    }
}

impl RollingHdCoverage {
    fn clear(&mut self) {
        self.next = 0;
        self.filled = 0;
        self.enhanced = 0;
        self.refused = 0;
        self.suppressed = 0;
        self.last_recorded_tick = None;
    }

    /// Record one unique guest field outcome. Repeated calls with the same
    /// `tick` (held fields or window redraws) are ignored so redraws never
    /// inflate guest-field coverage counts.
    fn record(&mut self, tick: u64, outcome: FieldHdOutcome) {
        if self.last_recorded_tick == Some(tick) {
            return;
        }
        self.last_recorded_tick = Some(tick);
        if self.filled == HD_COVERAGE_WINDOW {
            match self.ring[self.next] {
                FieldHdOutcome::Enhanced => self.enhanced -= 1,
                FieldHdOutcome::Refused => self.refused -= 1,
                FieldHdOutcome::Suppressed => self.suppressed -= 1,
            }
        } else {
            self.filled += 1;
        }
        self.ring[self.next] = outcome;
        match outcome {
            FieldHdOutcome::Enhanced => self.enhanced += 1,
            FieldHdOutcome::Refused => self.refused += 1,
            FieldHdOutcome::Suppressed => self.suppressed += 1,
        }
        self.next = (self.next + 1) % HD_COVERAGE_WINDOW;
    }

    fn snapshot(&self) -> HdCoverageSnapshot {
        HdCoverageSnapshot {
            total_fields: self.filled as u16,
            enhanced_fields: self.enhanced,
            refused_fields: self.refused,
            suppressed_fields: self.suppressed,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DisplayMode {
    scale: u32,
    crop: u32,
    camera: CameraAspect,
    interval: u64,
}

// A miss after sustained HD needs only a fresh prime. Short HD bursts
// back off (`20 -> 40 -> 64`) so transient mode switches or spikes recover
// quickly (~0.33-1.07 s at 60 Hz), while missing again right after recovering
// at `MAX_RECOVER` latches `SUPPRESS_RECOVER` (256 fields) so marginal
// periodic scenes (e.g. 64-good / 1-missed) stop flashing at ~1 Hz.
const PRIME: u16 = 8;
const STABLE: u16 = 60;
const RECOVER: u16 = 20;
const MAX_RECOVER: u16 = 64;
const SUPPRESS_RECOVER: u16 = 256;

struct Recovery {
    raster_invalidated: bool,
    required: u16,
    consecutive: u16,
}

impl Default for Recovery {
    fn default() -> Self {
        Self {
            raster_invalidated: false,
            required: PRIME,
            consecutive: 0,
        }
    }
}

impl Recovery {
    fn on_time(&mut self) -> bool {
        self.raster_invalidated = false;
        self.consecutive = self.consecutive.saturating_add(1);
        self.consecutive >= self.required
    }

    fn reset_transition(&mut self) {
        self.raster_invalidated = false;
        self.required = PRIME;
        self.consecutive = 0;
    }

    fn miss(&mut self) {
        if !self.raster_invalidated && self.consecutive >= self.required {
            self.required = if self.consecutive - self.required < STABLE {
                if self.required >= MAX_RECOVER {
                    SUPPRESS_RECOVER
                } else {
                    (self.required * 2).clamp(RECOVER, MAX_RECOVER)
                }
            } else {
                PRIME
            };
        }
        self.raster_invalidated = false;
        self.consecutive = 0;
    }
}

struct QueuedField {
    ordinal: u64,
    native: PresentedPostViField,
    refusal: Option<PresentationGeometryUnavailable>,
}

#[derive(Default)]
pub struct GeometryPlayback {
    pending: Option<QueuedField>,
    mode: Option<DisplayMode>,
    displayed_tick: Option<u64>,
    recovery: Recovery,
    raster_revision: Option<u64>,
    unavailable: u64,
    late: u64,
    rejected: u64,
    warming: u64,
    last_sharp: Option<bool>,
    switches: u64,
    shown: u64,
    refusal_counts: std::collections::BTreeMap<&'static str, u64>,
    pub eligible: u64,
    pub last_native_reason: Option<PresentationGeometryUnavailable>,
    current_fallback: Option<ScaleFallbackReason>,
    last_blocker: Option<ScaleFallbackReason>,
    pub enhanced: u64,
    pub native: u64,
    pub held: u64,
    coverage: RollingHdCoverage,
}

pub enum FrameChoice {
    Current,
    Hold,
    Buffered(PresentedPostViField),
}

impl GeometryPlayback {
    /// The worker drops old rasters when an override finishes loading.
    /// That gap says nothing about sustained throughput at the new revision.
    pub fn sync_raster_revision(&mut self, revision: u64) {
        if self
            .raster_revision
            .replace(revision)
            .is_some_and(|old| old != revision)
        {
            // The worker can return a completion, then a texture upload can
            // advance the revision before select. Keep the queued native
            // pixels but disqualify the already-taken raster at this boundary.
            if let Some(pending) = &mut self.pending {
                pending
                    .refusal
                    .get_or_insert(PresentationGeometryUnavailable::SettingChanged);
            }
            self.recovery.required = PRIME;
            self.recovery.raster_invalidated = true;
        }
    }

    /// Reset pipeline and recovery state to fresh 8-field priming while keeping
    /// the rolling HD coverage window intact (used when shell suppression such
    /// as diagnostic mode temporarily pauses geometry selection).
    pub fn reset_preserving_coverage(&mut self) {
        self.pending = None;
        self.displayed_tick = None;
        self.mode = None;
        self.recovery = Recovery::default();
        self.current_fallback = None;
        self.last_blocker = None;
        self.last_native_reason = None;
    }

    pub fn reset(&mut self) {
        self.reset_preserving_coverage();
        self.coverage.clear();
    }

    pub fn coverage(&self) -> HdCoverageSnapshot {
        self.coverage.snapshot()
    }

    /// Record one unique guest field suppressed outside geometry selection
    /// (e.g. non-wgpu renderer or diagnostic mode while >1× is requested).
    pub fn record_suppressed_field(&mut self, unique_id: u64) {
        self.coverage.record(unique_id, FieldHdOutcome::Suppressed);
    }

    fn miss(&mut self, reason: ScaleFallbackReason) {
        self.current_fallback = Some(reason);
        self.last_blocker = Some(reason);
        self.recovery.miss();
    }

    /// Blanked screens (`osViBlack`) and clean VI resolution changes are
    /// intentional video-mode transitions rather than GPU throughput misses;
    /// re-prime cleanly in `PRIME` fields instead of escalating backoff.
    fn transition_resync(&mut self) {
        self.current_fallback = Some(ScaleFallbackReason::Resyncing);
        self.last_blocker = Some(ScaleFallbackReason::Resyncing);
        self.recovery.reset_transition();
    }

    pub fn current_fallback(&self) -> Option<ScaleFallbackReason> {
        self.current_fallback
    }

    /// A worker can still be rendering the due field when the next VI arrives.
    /// Never delay guest execution or audio DMA for that optional result.
    pub fn poll_due(
        &mut self,
        control: &PresentationGeometryControl,
        advancing: bool,
    ) -> Option<PresentedPostViField> {
        let completed = if advancing {
            self.due().and_then(|due| control.take_completed_for(due))
        } else {
            None
        };
        self.sync_raster_revision(control.raster_revision());
        completed
    }

    fn due(&self) -> Option<&PresentedPostViField> {
        self.pending
            .as_ref()
            .filter(|f| f.refusal.is_none())
            .map(|f| &f.native)
    }

    // Count what reached the game surface, excluding skipped presents and overlays.
    pub fn submitted(&mut self, scale: u32) {
        let sharp = scale > 1;
        if self
            .last_sharp
            .replace(sharp)
            .is_some_and(|was| was != sharp)
        {
            self.switches += 1;
        }
        self.shown += 1;
    }

    fn record_refusal(&mut self, reason: PresentationGeometryUnavailable) {
        *self.refusal_counts.entry(reason.label()).or_insert(0) += 1;
    }

    /// Cumulative per-reason presentation geometry refusal counts across the session.
    pub fn refusal_reasons(&self) -> std::collections::BTreeMap<String, u64> {
        self.refusal_counts
            .iter()
            .map(|(&k, &v)| (k.to_owned(), v))
            .collect()
    }

    pub fn final_counters(&self, finished: u64, overwrites: u64, distinct: u64) -> String {
        format!(
            "shown={} switches={} unavailable={} late={} rejected={} warming={} finished={} ready_overwrites={} finished_unshown={}",
            self.shown, self.switches, self.unavailable, self.late, self.rejected, self.warming,
            finished, overwrites, finished.saturating_sub(distinct)
        )
    }

    pub fn select(
        &mut self,
        current: Option<(&PresentedPostViField, u64)>,
        completed: Option<PresentedPostViField>,
        scale: u32,
        crop: u32,
        camera: CameraAspect,
        interval: u64,
    ) -> FrameChoice {
        if !PresentationGeometryControl::trace_armed() {
            return self.select_traced(current, completed, scale, crop, camera, interval, &mut 0);
        }
        let tick = |field: &PresentedPostViField| field.presentation().noise_seed;
        let none = u64::MAX;
        let prior_tick = self.pending.as_ref().map_or(none, |q| tick(&q.native));
        let current_tick = current.map_or(none, |(field, _)| tick(field));
        let completed_tick = completed.as_ref().map_or(none, tick);
        let mut completion = if completed.is_some() { 7 } else { 0 };
        let choice = self.select_traced(
            current,
            completed,
            scale,
            crop,
            camera,
            interval,
            &mut completion,
        );
        PresentationGeometryControl::trace_select(GeometryTraceSelect {
            current_tick,
            prior_tick,
            interval,
            selected_scale: if self.current_fallback.is_none() && self.displayed_tick.is_some() {
                scale
            } else {
                1
            },
            consecutive: self.recovery.consecutive,
            required: self.recovery.required,
            last_refusal: match self.last_blocker {
                Some(ScaleFallbackReason::Unavailable(reason)) => Some(reason),
                _ => None,
            },
            resync: self.last_blocker == Some(ScaleFallbackReason::Resyncing),
            completed_tick,
            choice: match choice {
                FrameChoice::Buffered(ref field) if field.presentation_geometry().is_ok() => 0,
                FrameChoice::Buffered(_) => 1,
                FrameChoice::Hold => 2,
                FrameChoice::Current => 3,
            },
            completion,
            eligible: self.eligible,
            displayed_tick: self.displayed_tick.unwrap_or(none),
            pending_front: self.pending.as_ref().map_or(none, |q| tick(&q.native)),
            pending_back: self.pending.as_ref().map_or(none, |q| tick(&q.native)),
        });
        choice
    }

    /// `completion` receives the trace code for what happened to `completed`; see
    /// `GeometryTraceSelect::completion`. 7 means a reset discarded it unexamined.
    #[allow(clippy::too_many_arguments)]
    fn select_traced(
        &mut self,
        current: Option<(&PresentedPostViField, u64)>,
        completed: Option<PresentedPostViField>,
        scale: u32,
        crop: u32,
        camera: CameraAspect,
        interval: u64,
        completion: &mut u8,
    ) -> FrameChoice {
        let mode = DisplayMode {
            scale,
            crop,
            camera,
            interval,
        };
        if self.mode != Some(mode) {
            self.reset();
            self.mode = Some(mode);
        }
        use PresentationGeometryUnavailable as Reason;
        let Some((current, ordinal)) = current else {
            if self.pending.is_some() {
                self.held += 1;
                return FrameChoice::Hold;
            }
            return FrameChoice::Current;
        };

        let tick = |field: &PresentedPostViField| field.presentation().noise_seed;
        let is_blanked = |field: &PresentedPostViField| {
            field.width() == 0 || field.height() == 0 || field.presentation().blanked
        };
        let next = QueuedField {
            ordinal,
            native: current.share_native_field(),
            refusal: current
                .presentation_geometry()
                .err()
                .filter(|reason| *reason != Reason::Pending),
        };
        if next.refusal.is_none() {
            self.eligible += 1;
        }
        let Some(QueuedField {
            ordinal: prior,
            native: due,
            refusal,
        }) = self.pending.replace(next)
        else {
            let current_tick = tick(current);
            self.displayed_tick = Some(current_tick);
            self.current_fallback = Some(ScaleFallbackReason::Priming);
            let outcome = if !is_blanked(current)
                && self
                    .pending
                    .as_ref()
                    .is_some_and(|queued| queued.refusal.is_some())
            {
                FieldHdOutcome::Refused
            } else {
                FieldHdOutcome::Suppressed
            };
            self.coverage.record(current_tick, outcome);
            return FrameChoice::Current;
        };

        // Keep exactly one offered field, including its original pixels. A
        // resize or skipped retrace must never stage the old size or timeline.
        // The interlaced comparator can alternate long and short fields.
        let timeline_ok = tick(current) > tick(&due)
            && ordinal.checked_sub(prior) == Some(MAX_LAG_FIELDS as u64);
        let size_changed = (current.width(), current.height()) != (due.width(), due.height());
        let blank_transition = is_blanked(current) || is_blanked(&due);
        if !timeline_ok || size_changed || blank_transition {
            let current_tick = tick(current);
            self.displayed_tick = Some(current_tick);
            if timeline_ok && (size_changed || blank_transition) {
                self.transition_resync();
            } else {
                self.miss(ScaleFallbackReason::Resyncing);
            }
            self.coverage.record(current_tick, FieldHdOutcome::Suppressed);
            return FrameChoice::Current;
        }

        if let Some(result) = &completed {
            *completion = if tick(result) < tick(&due) { 3 } else { 2 };
        }
        let due_tick = tick(&due);
        if let Some(reason) = refusal {
            self.unavailable += 1;
            self.record_refusal(reason);
            self.last_native_reason = Some(reason);
            self.miss(ScaleFallbackReason::Unavailable(reason));
            self.coverage.record(due_tick, FieldHdOutcome::Refused);
        } else if let Some(field) = completed.filter(|field| field.same_native_field(&due)) {
            match field.presentation_geometry() {
                Ok(image) if image.scale() == scale => {
                    if self.recovery.on_time() {
                        *completion = 1;
                        self.displayed_tick = Some(due_tick);
                        self.enhanced += 1;
                        self.current_fallback = None;
                        self.coverage.record(due_tick, FieldHdOutcome::Enhanced);
                        return FrameChoice::Buffered(field);
                    }
                    self.warming += 1;
                    self.current_fallback = Some(ScaleFallbackReason::WarmingUp(
                        fn64_ui::couch::ScaleRecovery {
                            consecutive: self.recovery.consecutive,
                            required: self.recovery.required,
                            last_blocker: self.last_blocker.map(ScaleFallbackReason::label),
                        },
                    ));
                    *completion = 8;
                    self.coverage.record(due_tick, FieldHdOutcome::Suppressed);
                }
                other => {
                    let (code, reason) = match other {
                        Ok(_) => (4, Reason::SettingChanged),
                        Err(Reason::Pending) => (6, Reason::Pending),
                        Err(reason) => (5, reason),
                    };
                    *completion = code;
                    self.rejected += 1;
                    self.record_refusal(reason);
                    self.last_native_reason = Some(reason);
                    self.miss(ScaleFallbackReason::Unavailable(reason));
                    self.coverage.record(due_tick, FieldHdOutcome::Refused);
                }
            }
        } else {
            self.late += 1;
            self.record_refusal(Reason::TimedOut);
            self.last_native_reason = Some(Reason::TimedOut);
            self.miss(ScaleFallbackReason::Unavailable(Reason::TimedOut));
            self.coverage.record(due_tick, FieldHdOutcome::Refused);
        }

        if self.displayed_tick == Some(due_tick) {
            self.held += 1;
            return FrameChoice::Hold;
        }
        self.displayed_tick = Some(due_tick);
        self.native += 1;
        FrameChoice::Buffered(due)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use fn64_render::{PresentationGeometry, ViPresentation, ViScanoutRegisters, ViScanoutState};
    fn field(tick: u64) -> PresentedPostViField {
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 2;
        words[2] = 3;
        words[9] = 3;
        words[10] = 4;
        let presentation = ViPresentation {
            noise_seed: tick,
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
            ..Default::default()
        };
        let mut field = PresentedPostViField::rgba8888(presentation, 3, 2, vec![1; 24]).unwrap();
        field.set_presentation_geometry(Err(PresentationGeometryUnavailable::Pending));
        field
    }
    fn complete(field: &PresentedPostViField) -> PresentedPostViField {
        complete_at_scale(field, 2)
    }
    fn complete_at_scale(field: &PresentedPostViField, scale: u32) -> PresentedPostViField {
        let mut copy = field.share_native_field();
        let (w, h) = (field.width() * scale, field.height() * scale);
        copy.set_presentation_geometry(Ok(PresentationGeometry::rgba8888(
            0,
            scale,
            w,
            h,
            vec![1; (w * h * 4) as usize],
        )
        .unwrap()));
        copy
    }
    fn rejected(
        field: &PresentedPostViField,
        reason: PresentationGeometryUnavailable,
    ) -> PresentedPostViField {
        let mut copy = field.share_native_field();
        copy.set_presentation_geometry(Err(reason));
        copy
    }

    fn enhanced(choice: &FrameChoice) -> bool {
        matches!(choice, FrameChoice::Buffered(f) if f.presentation_geometry().is_ok())
    }

    // A result is due at the next field. Lost jobs stay lost even when the
    // following one is quick. Count real choice changes, ignoring repeats.
    fn switches(pattern: &[u8], count: usize) -> usize {
        let mut buffer = GeometryPlayback::default();
        let mut ready = None;
        let mut last = false;
        let mut switches = 0;
        for i in 0..count {
            let kind = pattern[i % pattern.len()];
            let mut current = field(i as u64 * 10);
            if kind == b'N' {
                current.set_presentation_geometry(Err(
                    PresentationGeometryUnavailable::UnsupportedTask,
                ));
            }
            let choice = buffer.select(
                Some((&current, i as u64)),
                ready,
                2,
                1,
                CameraAspect::Original,
                10,
            );
            if !matches!(choice, FrameChoice::Hold) {
                switches += usize::from(last != enhanced(&choice));
                last = enhanced(&choice);
            }
            ready = (kind == b'G').then(|| complete(&current));
        }
        switches
    }

    #[test]
    fn alternating_interlaced_deadlines_prime_without_extending_the_queue() {
        let mut buffer = GeometryPlayback::default();
        let mut tick = 0;
        let mut previous = None;
        for i in 0..=8 {
            let current = field(tick);
            let choice = buffer.select(
                Some((&current, i)),
                previous.as_ref().map(complete),
                2,
                1,
                CameraAspect::Original,
                1_564_063,
            );
            assert_eq!(enhanced(&choice), i == 8);
            assert_eq!(buffer.recovery.consecutive, i as u16);
            previous = Some(current);
            tick += if i % 2 == 0 { 1_570_011 } else { 1_558_115 };
        }
    }

    #[test]
    fn retrace_discontinuities_discard_matching_completions() {
        for (ordinal, tick, resize, interval) in [
            (4, 30, false, 10),
            (2, 30, false, 10),
            (3, 20, false, 10),
            (3, 19, false, 10),
            (3, 30, true, 10),
            (3, 30, false, 11),
        ] {
            let mut playback = GeometryPlayback::default();
            let a = field(10);
            let b = field(20);
            choose(&mut playback, &a, None);
            choose(&mut playback, &b, Some(complete(&a)));
            assert_eq!(playback.recovery.consecutive, 1);
            let c = if resize {
                let mut presentation = field(tick).presentation();
                let mut words = presentation.scanout.registers().unwrap().words();
                words[9] = 4;
                presentation.scanout =
                    ViScanoutState::Registers(ViScanoutRegisters::from_words(words));
                PresentedPostViField::rgba8888(presentation, 4, 2, vec![0; 32]).unwrap()
            } else {
                field(tick)
            };
            let choice = playback.select(
                Some((&c, ordinal)),
                Some(complete(&b)),
                2,
                1,
                CameraAspect::Original,
                interval,
            );
            assert!(matches!(choice, FrameChoice::Current));
            assert_eq!(playback.recovery.consecutive, 0);
        }
    }

    #[test]
    fn brief_sharpenable_stretches_do_not_flash() {
        assert_eq!(switches(b"NNGG", 120), 0);
    }

    #[test]
    fn a_missed_deadline_cannot_flash_back_to_sharp_on_the_next_result() {
        assert_eq!(switches(b"GGGGGGGGGGGGGGGG---", 380), 2);
    }

    fn choose(
        buffer: &mut GeometryPlayback,
        current: &PresentedPostViField,
        result: Option<PresentedPostViField>,
    ) -> FrameChoice {
        buffer.select(
            Some((current, current.presentation().noise_seed / 10)),
            result,
            2,
            1,
            CameraAspect::Original,
            10,
        )
    }

    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    pub(crate) fn prime_from(buffer: &mut GeometryPlayback, start: u64) -> u64 {
        let mut previous = field(start);
        assert!(
            matches!(choose(buffer, &previous, None), FrameChoice::Current),
            "the first field must come from the restored timeline"
        );
        for i in 1..=PRIME {
            let current = field(start + u64::from(i) * 10);
            let choice = choose(buffer, &current, Some(complete(&previous)));
            assert_eq!(enhanced(&choice), i == PRIME, "field {i} after restore");
            previous = current;
        }
        previous.presentation().noise_seed + 10
    }

    #[test]
    fn steady_stream_shows_each_result_one_field_later_and_ignores_redraws() {
        let mut buffer = GeometryPlayback::default();
        let mut previous = field(0);
        assert!(matches!(
            choose(&mut buffer, &previous, None),
            FrameChoice::Current
        ));
        for i in 1..=40 {
            let current = field(i * 10);
            assert!(matches!(
                buffer.select(None, None, 2, 1, CameraAspect::Original, 10),
                FrameChoice::Hold
            ));
            assert!(buffer.due().unwrap().same_native_field(&previous));
            let choice = choose(&mut buffer, &current, Some(complete(&previous)));
            assert_eq!(enhanced(&choice), i >= u64::from(PRIME));
            if i > 1 {
                assert!(
                    matches!(choice, FrameChoice::Buffered(f) if f.same_native_field(&previous))
                );
            }
            previous = current;
        }
        assert_eq!(buffer.warming, u64::from(PRIME) - 1);
        assert_eq!(buffer.late, 0);
    }

    #[test]
    fn rejection_and_unavailable_fields_reset_the_run_without_resetting_backoff() {
        use PresentationGeometryUnavailable::{GpuRenderFailed, UnsupportedTask};
        let mut buffer = GeometryPlayback::default();
        let mut current = field(0);
        choose(&mut buffer, &current, None);
        let mut next_tick = 0;
        let mut advance = |buffer: &mut GeometryPlayback, fail, unsupported| {
            next_tick += 10;
            let mut next = field(next_tick);
            if unsupported {
                next.set_presentation_geometry(Err(UnsupportedTask));
            }
            let completed = buffer.due().map(|due| {
                if fail {
                    rejected(due, GpuRenderFailed)
                } else {
                    complete(due)
                }
            });
            let choice = choose(buffer, &next, completed);
            if next_tick > 10 {
                assert!(
                    matches!(&choice, FrameChoice::Buffered(f) if f.same_native_field(&current))
                );
            }
            current = next;
            enhanced(&choice)
        };
        for i in 1..=PRIME {
            assert_eq!(advance(&mut buffer, false, false), i == PRIME);
        }
        assert!(!advance(&mut buffer, true, false));
        assert_eq!(buffer.last_native_reason, Some(GpuRenderFailed));
        for i in 1..=RECOVER {
            assert_eq!(advance(&mut buffer, false, i == RECOVER), i == RECOVER);
        }
        assert!(!advance(&mut buffer, false, false));
        assert_eq!(buffer.last_native_reason, Some(UnsupportedTask));
        for _ in 1..RECOVER * 2 {
            assert!(!advance(&mut buffer, false, false));
        }
        assert!(!advance(&mut buffer, true, false));
        for i in 1..=RECOVER * 2 {
            assert_eq!(advance(&mut buffer, false, false), i == RECOVER * 2);
        }
        assert_eq!((buffer.rejected, buffer.unavailable), (2, 1));
    }

    #[test]
    fn hd_override_reaches_display_after_a_fresh_prime_despite_prior_backoff() {
        use fn64_render_wgpu::texture_pack::{
            encode_rgba8_png, OverrideLoadStatus, RomSha256, TextureHash, TexturePackConfig,
        };
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let control = PresentationGeometryControl::default();
        let rom = RomSha256::try_new("c".repeat(64)).unwrap();
        let cfg = TexturePackConfig::for_rom(tmp.path(), &rom);
        let key = TextureHash::from_rgba8(3, 2, &[1; 24]).unwrap();
        let pixels = [0x12, 0x34, 0x56, 0xff].repeat(24);
        std::fs::create_dir_all(&cfg.override_dir).unwrap();
        std::fs::write(
            cfg.override_dir.join(format!("{key}.png")),
            encode_rgba8_png(6, 4, &pixels).unwrap(),
        )
        .unwrap();
        assert_eq!(control.configure_texture_pack(cfg).unwrap(), 1);
        assert!(control.wait_for_boot_texture_staging(Duration::from_secs(5)));
        let mut playback = GeometryPlayback::default();
        let mut previous = field(0);
        playback.sync_raster_revision(control.raster_revision());
        choose(&mut playback, &previous, None);
        for i in 1..=PRIME {
            let current = field(u64::from(i) * 10);
            choose(&mut playback, &current, Some(complete(&previous)));
            previous = current;
        }
        let mut tick = previous.presentation().noise_seed + 10;
        previous = field(tick);
        choose(&mut playback, &previous, None);
        assert_eq!(playback.recovery.required, RECOVER);
        let pack = control.texture_pack();
        let _ = pack.poll_or_request_override(&key);
        assert!(control.wait_for_pending_texture_overrides(Duration::from_secs(5)));
        let OverrideLoadStatus::Ready(image) = pack.poll_or_request_override(&key) else {
            panic!("expected the loaded override");
        };
        // The field offered before the upload cannot carry the new revision.
        playback.sync_raster_revision(control.raster_revision());
        tick += 10;
        previous = field(tick);
        assert!(!enhanced(&choose(&mut playback, &previous, None)));
        for i in 1..=PRIME {
            tick += 10;
            let next = field(tick);
            playback.sync_raster_revision(control.raster_revision());
            let mut hd = previous.share_native_field();
            hd.set_presentation_geometry(Ok(PresentationGeometry::rgba8888(
                0,
                2,
                6,
                4,
                image.mip_levels()[0].clone(),
            )
            .unwrap()));
            let choice = choose(&mut playback, &next, Some(hd));
            assert_eq!(enhanced(&choice), i == PRIME);
            if i == PRIME {
                let FrameChoice::Buffered(selected) = choice else {
                    panic!("expected HD field")
                };
                assert!(selected.same_native_field(&previous));
                assert_eq!(selected.presentation_geometry().unwrap().rgba8(), pixels);
                assert_eq!(playback.current_fallback(), None);
            }
            previous = next;
        }
    }

    /// A latched consumer forces the same ordering independent of host load.
    /// Exercise the emulation thread, playout, frame mailbox and offline AI DMA
    /// capture. The renderer test separately stalls the real GPU worker.
    #[test]
    fn stalled_window_65ms_missing_4x_preserves_guest_fields_and_audio_dma_order() {
        use crate::emulation_session::EmulationSession;
        use crate::flight_recorder::video::OfflineAudioCaptureBackend;
        use fn64_audio::{AudioBackend, AudioConfig, GuestPcm16};
        use fn64_runtime::{AiDmaId, AiDmaRequest, AiDmaStart, EmulatedInstant, RdramAddr, TvType};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        let (finished, progress) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let timeout = Duration::from_secs(5);
        let session = EmulationSession::<(), _, (), _>::spawn(Arc::new(|_| {}), move |mut emu| {
            let control = PresentationGeometryControl::default();
            control.set_scale(Some(fn64_render_wgpu::PresentationGeometryScale::X4));
            let mut playback = GeometryPlayback::default();
            let select = |playback: &mut GeometryPlayback, current: &PresentedPostViField, completed| {
                playback.select(
                    Some((current, current.presentation().noise_seed / 10)),
                    completed,
                    4,
                    1,
                    CameraAspect::Original,
                    10,
                )
            };
            let (mut audio, capture) = OfflineAudioCaptureBackend::new(TvType::Ntsc);
            let config = AudioConfig::new(32_000, 2);
            audio.create(&config).unwrap();
            let mut previous = field(0);
            select(&mut playback, &previous, None);
            emu.announce_ready(());
            for ordinal in 1..=4 {
                let next = field(ordinal * 10);
                assert!(playback.due().unwrap().same_native_field(&previous));
                let completed = playback.poll_due(&control, true);
                assert!(completed.is_none());
                let choice = select(&mut playback, &next, completed);
                if ordinal > 1 {
                    assert!(matches!(choice, FrameChoice::Buffered(ref f) if f.same_native_field(&previous)));
                }
                emu.publish_frame(ordinal);
                let id = AiDmaId::new(ordinal);
                let pcm = [ordinal as i16; 1024];
                audio.queue_dma(id, GuestPcm16::new(&pcm, config.channels)).unwrap();
                audio.notify_dma_started(AiDmaStart {
                    id,
                    request: AiDmaRequest {
                        dram_addr: RdramAddr::from_offset(0x1000),
                        len: 2048,
                        sample_rate_hz: 32_000,
                    },
                    started_at: EmulatedInstant::new(ordinal * 1_562_500),
                    dacrate: 1_519,
                }).unwrap();
                previous = next;
            }
            assert_eq!(playback.late, 4);
            assert_eq!(capture.unattributed_chunks(), 0);
            finished.send(capture.snapshot_segments()).unwrap();
            blocked.recv_timeout(timeout).unwrap();
            for i in 1..=PRIME {
                let next = field(previous.presentation().noise_seed + 10);
                let choice = select(&mut playback, &next, Some(complete_at_scale(&previous, 4)));
                assert_eq!(enhanced(&choice), i == PRIME);
                previous = next;
            }
            assert_eq!(playback.enhanced, 1);
        }).unwrap();
        session.wait_ready().unwrap();
        std::thread::sleep(Duration::from_millis(65));
        let segments = progress.recv_timeout(timeout).unwrap();
        assert_eq!(segments.len(), 4);
        for (ordinal, segment) in (1..=4).zip(segments) {
            assert_eq!(segment.dma_id.get(), ordinal);
            assert_eq!(segment.interleaved_i16, [ordinal as i16; 1024]);
        }
        assert_eq!(session.frames().published(), 4);
        assert_eq!(session.frames().superseded(), 3);
        assert_eq!(session.take_frame(), Some(4));
        release.send(()).unwrap();
        session.join().unwrap();
    }

    #[test]
    fn raster_revision_between_take_and_selection_discards_the_old_completion() {
        let mut playback = GeometryPlayback::default();
        playback.sync_raster_revision(1);
        let mut previous = field(0);
        choose(&mut playback, &previous, None);
        for i in 1..=PRIME {
            let next = field(u64::from(i) * 10);
            choose(&mut playback, &next, Some(complete(&previous)));
            previous = next;
        }
        let ready = complete(&previous);
        playback.sync_raster_revision(2);
        let next = field(previous.presentation().noise_seed + 10);
        let choice = choose(&mut playback, &next, Some(ready));
        assert!(matches!(choice, FrameChoice::Buffered(ref f)
            if f.same_native_field(&previous) && f.presentation_geometry().is_err()));
        assert_eq!(
            playback.last_native_reason,
            Some(PresentationGeometryUnavailable::SettingChanged)
        );
        assert_eq!(playback.recovery.required, PRIME);
    }

    #[test]
    fn raster_invalidation_only_forgives_the_transition_gap() {
        let mut playback = GeometryPlayback::default();
        playback.sync_raster_revision(1);
        for _ in 0..PRIME {
            playback.recovery.on_time();
        }
        playback.sync_raster_revision(2);
        playback.recovery.miss();
        assert_eq!(playback.recovery.required, PRIME);
        for i in 1..=PRIME {
            playback.sync_raster_revision(2 + u64::from(i));
            assert_eq!(playback.recovery.on_time(), i == PRIME);
        }
        playback.recovery.miss();
        assert_eq!(playback.recovery.required, RECOVER);
    }

    #[test]
    fn isolated_miss_after_stable_playback_recovers_with_one_prime_run() {
        let mut recovery = Recovery::default();
        for _ in 0..PRIME + STABLE {
            recovery.on_time();
        }
        recovery.miss();
        for i in 1..=PRIME {
            assert_eq!(recovery.on_time(), i == PRIME);
        }
    }

    #[test]
    fn misses_back_off_to_a_bound_and_a_stable_run_restores_the_shorter_retry() {
        let mut recovery = Recovery::default();
        for expected in [
            RECOVER,
            RECOVER * 2,
            MAX_RECOVER,
            SUPPRESS_RECOVER,
            SUPPRESS_RECOVER,
        ] {
            for _ in 0..recovery.required {
                recovery.on_time();
            }
            recovery.miss();
            assert_eq!(recovery.required, expected);
        }
        for _ in 0..SUPPRESS_RECOVER + STABLE {
            recovery.on_time();
        }
        recovery.miss();
        assert_eq!(recovery.required, PRIME);
    }

    #[test]
    fn switches_count_submitted_quality_changes_and_unshown_counts_finished_images() {
        let mut buffer = GeometryPlayback::default();
        for scale in [1, 1, 2, 4, 4, 1] {
            buffer.submitted(scale);
        }
        buffer.reset();
        let counters = buffer.final_counters(9, 2, 3);
        assert!(counters.contains("shown=6 switches=2 "));
        assert!(counters.ends_with("finished=9 ready_overwrites=2 finished_unshown=6"));
    }

    #[test]
    fn camera_change_skipped_retrace_and_reset_cannot_reuse_a_completion() {
        let mut buffer = GeometryPlayback::default();
        let old = field(10);
        let now = field(20);
        choose(&mut buffer, &old, None);
        assert!(matches!(
            buffer.select(
                Some((&now, 2)),
                Some(complete(&old)),
                2,
                1,
                CameraAspect::Widescreen,
                10
            ),
            FrameChoice::Current
        ));
        assert!(matches!(
            buffer.select(
                Some((&field(50), 5)),
                Some(complete(&now)),
                2,
                1,
                CameraAspect::Widescreen,
                10
            ),
            FrameChoice::Current
        ));
        buffer.reset();
        assert!(buffer.due().is_none());
        assert!(matches!(
            choose(&mut buffer, &field(60), Some(complete(&now))),
            FrameChoice::Current
        ));
        assert_eq!(buffer.enhanced, 0);
    }

    #[test]
    fn resync_then_unpublished_target_recovers_only_from_new_matching_fields() {
        let mut buffer = GeometryPlayback::default();
        let first = field(0);
        let _ = choose(&mut buffer, &first, None);
        let mut skipped = field(20);
        skipped.set_presentation_geometry(Err(
            PresentationGeometryUnavailable::AwaitingPublishedTarget,
        ));
        assert!(matches!(
            choose(&mut buffer, &skipped, Some(complete(&first))),
            FrameChoice::Current
        ));
        assert_eq!(
            buffer.current_fallback(),
            Some(ScaleFallbackReason::Resyncing)
        );
        let mut prev = field(30);
        assert!(matches!(
            choose(&mut buffer, &prev, None),
            FrameChoice::Hold
        ));
        assert_eq!(
            buffer.current_fallback(),
            Some(ScaleFallbackReason::Unavailable(
                PresentationGeometryUnavailable::AwaitingPublishedTarget
            ))
        );
        for i in 1..=PRIME {
            let next = field(30 + u64::from(i) * 10);
            let choice = choose(&mut buffer, &next, Some(complete(&prev)));
            assert_eq!(enhanced(&choice), i == PRIME);
            if i < PRIME {
                assert_eq!(
                    buffer.current_fallback(),
                    Some(ScaleFallbackReason::WarmingUp(
                        fn64_ui::couch::ScaleRecovery {
                            consecutive: i,
                            required: PRIME,
                            last_blocker: Some("awaiting target"),
                        }
                    ))
                );
            }
            prev = next;
        }
        assert_eq!(buffer.current_fallback(), None);
        PresentationGeometryControl::trace_flush();
    }

    #[test]
    fn trace_completion_codes_name_why_a_completion_did_not_win() {
        let frames: Vec<_> = (0..6).map(|i| field(10 * i)).collect();
        let mut buffer = GeometryPlayback::default();
        let mut code = 0;
        let select = |buffer: &mut GeometryPlayback,
                      i: usize,
                      result: Option<PresentedPostViField>,
                      code: &mut u8| {
            *code = if result.is_some() { 7 } else { 0 };
            buffer.select_traced(
                Some((&frames[i], i as u64)),
                result,
                2,
                1,
                CameraAspect::Original,
                10,
                code,
            )
        };
        select(&mut buffer, 0, None, &mut code);
        assert_eq!(code, 0);
        select(&mut buffer, 1, Some(complete(&field(0))), &mut code);
        assert_eq!(
            code, 2,
            "a different allocation is never in the pending window"
        );
        assert!(matches!(
            select(&mut buffer, 2, Some(complete(&frames[1])), &mut code),
            FrameChoice::Buffered(_)
        ));
        assert_eq!(code, 8, "on time during warm-up");
        assert!(matches!(
            select(&mut buffer, 3, Some(complete(&frames[1])), &mut code),
            FrameChoice::Buffered(_)
        ));
        assert_eq!(code, 3, "older than the due field");
        let mut wrong_scale = frames[3].share_native_field();
        wrong_scale.set_presentation_geometry(Ok(PresentationGeometry::rgba8888(
            0,
            4,
            12,
            8,
            vec![1; 384],
        )
        .unwrap()));
        select(&mut buffer, 4, Some(wrong_scale), &mut code);
        assert_eq!(code, 4);
    }

    #[test]
    fn current_fallback_tracks_priming_warming_active_and_refusals() {
        use PresentationGeometryUnavailable::{TimedOut, UnsupportedTask};

        let mut buffer = GeometryPlayback::default();
        let mut previous = field(0);

        // Initial field primes the 1-field pipeline.
        let _ = choose(&mut buffer, &previous, None);
        assert_eq!(buffer.current_fallback(), Some(ScaleFallbackReason::Priming));

        // Warming up until PRIME consecutive on-time results arrive.
        for i in 1..u64::from(PRIME) {
            let current = field(i * 10);
            let _ = choose(&mut buffer, &current, Some(complete(&previous)));
            assert_eq!(
                buffer.current_fallback(),
                Some(ScaleFallbackReason::WarmingUp(
                    fn64_ui::couch::ScaleRecovery {
                        consecutive: i as u16,
                        required: PRIME,
                        last_blocker: None,
                    }
                )),
                "field {i} should report warming up"
            );
            previous = current;
        }

        // At PRIME, enhanced scale is active -> fallback clears to None.
        let active = field(u64::from(PRIME) * 10);
        let choice = choose(&mut buffer, &active, Some(complete(&previous)));
        assert!(enhanced(&choice));
        assert_eq!(buffer.current_fallback(), None);

        // Held redraw preserves the active state.
        let hold = buffer.select(None, None, 2, 1, CameraAspect::Original, 10);
        assert!(matches!(hold, FrameChoice::Hold));
        assert_eq!(buffer.current_fallback(), None);

        // Missing completion reports TimedOut.
        let late_tick = field((u64::from(PRIME) + 1) * 10);
        let _ = choose(&mut buffer, &late_tick, None);
        assert_eq!(
            buffer.current_fallback(),
            Some(ScaleFallbackReason::Unavailable(TimedOut))
        );

        // UnsupportedTask queued on the previous field reports UnsupportedTask.
        let mut unsupported = field((u64::from(PRIME) + 2) * 10);
        unsupported.set_presentation_geometry(Err(UnsupportedTask));
        let _ = choose(&mut buffer, &unsupported, Some(complete(&late_tick)));
        assert_eq!(
            buffer.current_fallback(),
            Some(ScaleFallbackReason::WarmingUp(
                fn64_ui::couch::ScaleRecovery {
                    consecutive: 1,
                    required: RECOVER,
                    last_blocker: Some("timed out"),
                },
            ))
        );
        let after_unsupported = field((u64::from(PRIME) + 3) * 10);
        let _ = choose(&mut buffer, &after_unsupported, None);
        assert_eq!(
            buffer.current_fallback(),
            Some(ScaleFallbackReason::Unavailable(UnsupportedTask))
        );
        assert_eq!(
            buffer.current_fallback().map(ScaleFallbackReason::label),
            Some("unsupported scene")
        );
    }

    #[test]
    fn rolling_hd_coverage_tracks_unique_fields_and_ignores_repeated_redraws() {
        use PresentationGeometryUnavailable::UnsupportedTask;

        let mut buffer = GeometryPlayback::default();
        let mut previous = field(0);
        // Field 0 (tick 0): priming -> Suppressed.
        let _ = choose(&mut buffer, &previous, None);
        assert_eq!(
            buffer.coverage(),
            HdCoverageSnapshot {
                total_fields: 1,
                enhanced_fields: 0,
                refused_fields: 0,
                suppressed_fields: 1,
            }
        );

        // 50 repeated window redraws (current = None) must NOT count as new guest fields.
        for _ in 0..50 {
            let choice = buffer.select(None, None, 2, 1, CameraAspect::Original, 10);
            assert!(matches!(choice, FrameChoice::Hold));
        }
        assert_eq!(buffer.coverage().total_fields, 1);

        // Advance through PRIME (8) on-time completions plus 10 more steady HD fields.
        // Tick 0 was already counted at priming; ticks 10..=60 (6 ticks) are warming
        // (Suppressed); ticks 70..=170 (11 ticks) are Enhanced.
        for i in 1..=u64::from(PRIME) + 10 {
            let current = field(i * 10);
            // Interleave redraws on every guest field.
            let _ = buffer.select(None, None, 2, 1, CameraAspect::Original, 10);
            let _ = choose(&mut buffer, &current, Some(complete(&previous)));
            previous = current;
        }
        assert_eq!(
            buffer.coverage(),
            HdCoverageSnapshot {
                total_fields: 18,
                enhanced_fields: 11,
                refused_fields: 0,
                suppressed_fields: 7,
            }
        );
        assert_eq!(buffer.coverage().hd_share_percent(), Some(61));

        // Queue one refused field (UnsupportedTask) and one late/timed-out field.
        let mut refused = field((u64::from(PRIME) + 11) * 10);
        refused.set_presentation_geometry(Err(UnsupportedTask));
        let _ = choose(&mut buffer, &refused, Some(complete(&previous)));
        let next_after_refused = field((u64::from(PRIME) + 12) * 10);
        let _ = choose(&mut buffer, &next_after_refused, None);
        let next_after_late = field((u64::from(PRIME) + 13) * 10);
        let _ = choose(&mut buffer, &next_after_late, None);

        let snap = buffer.coverage();
        assert_eq!(
            snap.total_fields,
            snap.enhanced_fields + snap.refused_fields + snap.suppressed_fields
        );
        assert_eq!(snap.enhanced_fields, 12);
        assert_eq!(snap.refused_fields, 2);
        assert_eq!(snap.suppressed_fields, 7);

        // Rolling window caps cleanly at HD_COVERAGE_WINDOW and drops old regime.
        let mut cur = next_after_late;
        let mut tick_idx = u64::from(PRIME) + 14;
        for _ in 0..HD_COVERAGE_WINDOW + usize::from(RECOVER) + 10 {
            let next = field(tick_idx * 10);
            tick_idx += 1;
            let _ = choose(&mut buffer, &next, Some(complete(&cur)));
            cur = next;
        }
        let steady = buffer.coverage();
        assert_eq!(steady.total_fields as usize, HD_COVERAGE_WINDOW);
        assert_eq!(steady.enhanced_fields as usize, HD_COVERAGE_WINDOW);
        assert_eq!(steady.refused_fields, 0);
        assert_eq!(steady.suppressed_fields, 0);
        assert_eq!(steady.hd_share_percent(), Some(100));
    }

    #[test]
    fn reset_preserving_coverage_retains_window_and_restores_8_field_prime() {
        let mut buffer = GeometryPlayback::default();
        let mut prev = field(0);
        let _ = choose(&mut buffer, &prev, None);
        for i in 1..=u64::from(PRIME) + 2 {
            let next = field(i * 10);
            let _ = choose(&mut buffer, &next, Some(complete(&prev)));
            prev = next;
        }
        let before = buffer.coverage();
        assert_eq!(before.enhanced_fields, 3);

        // Enter temporary suppression (e.g. diagnostic mode): pipeline resets
        // to fresh PRIME without wiping coverage, and suppressed ticks record cleanly.
        buffer.reset_preserving_coverage();
        buffer.record_suppressed_field(500);
        buffer.record_suppressed_field(510);
        let during = buffer.coverage();
        assert_eq!(during.enhanced_fields, before.enhanced_fields);
        assert_eq!(during.suppressed_fields, before.suppressed_fields + 2);

        // Resuming HD recovers in exactly PRIME (8) on-time fields, not 32-field backoff.
        let mut cur = field(600);
        assert!(matches!(choose(&mut buffer, &cur, None), FrameChoice::Current));
        for i in 1..=u64::from(PRIME) {
            let next = field(600 + i * 10);
            let choice = choose(&mut buffer, &next, Some(complete(&cur)));
            assert_eq!(
                enhanced(&choice),
                i == u64::from(PRIME),
                "resumed field {i} should re-enter HD at PRIME={PRIME}"
            );
            cur = next;
        }
    }

    #[test]
    fn transient_mode_switch_and_spike_recover_within_bounded_window_without_strobing() {
        // Marginal oscillating scenes still never strobe.
        assert_eq!(switches(b"NNGG", 120), 0);
        assert_eq!(switches(b"GGGGGGGGGGGGGGGG---", 380), 2);

        // Marginal periodic 64-good / 1-missed bursts escalate past the 64-field
        // ceiling into `SUPPRESS_RECOVER` so recurring ~1 Hz 1-field HD flashes
        // terminate cleanly instead of repeating indefinitely.
        let mut marginal_64 = vec![b'G'; 64];
        marginal_64.push(b'-');
        assert_eq!(
            switches(&marginal_64, 65 * 20),
            8,
            "64-good / 1-missed bursts must saturate into suppression with 0 recurring flashes"
        );
        assert_eq!(
            switches(&marginal_64, 65 * 60),
            8,
            "longer marginal 64-good / 1-missed runs must add 0 further switches after saturation"
        );

        // Ordinary transient misses recover quickly (`RECOVER = 20`, then
        // `40`, `64`), while a ceiling miss latches `SUPPRESS_RECOVER` (256)
        // and a clean sustained run (`required + STABLE`) resets to `PRIME`.
        let mut recovery = Recovery::default();
        for _ in 0..PRIME {
            recovery.on_time();
        }
        recovery.miss();
        assert_eq!(recovery.required, RECOVER);
        for _ in 0..RECOVER {
            recovery.on_time();
        }
        recovery.miss();
        assert_eq!(recovery.required, RECOVER * 2);
        for _ in 0..RECOVER * 2 {
            recovery.on_time();
        }
        recovery.miss();
        assert_eq!(recovery.required, MAX_RECOVER);
        for _ in 0..MAX_RECOVER + STABLE {
            recovery.on_time();
        }
        recovery.miss();
        assert_eq!(recovery.required, PRIME);
    }

    #[test]
    fn blanked_and_resolution_transitions_reprime_without_escalating_backoff() {
        let mut buffer = GeometryPlayback::default();
        let mut tick = 0u64;
        let mut ordinal = 0u64;
        let mut prev = field(tick);
        assert!(matches!(
            buffer.select(Some((&prev, ordinal)), None, 2, 1, CameraAspect::Original, 10),
            FrameChoice::Current
        ));
        // Reach steady HD in PRIME fields, then stay for fewer than STABLE fields.
        for _ in 0..u64::from(PRIME) + 5 {
            tick += 10;
            ordinal += 1;
            let cur = field(tick);
            let _ = buffer.select(
                Some((&cur, ordinal)),
                Some(complete(&prev)),
                2,
                1,
                CameraAspect::Original,
                10,
            );
            prev = cur;
        }
        assert_eq!(buffer.current_fallback(), None);

        // Emit 6 blanked (`0x0`, `osViBlack`) fields with `UnsupportedScanout` refusal.
        let blank = |t: u64| {
            let mut words = [0u32; ViScanoutRegisters::WORD_COUNT];
            words[0] = 0x13056;
            words[2] = 3;
            let mut f = PresentedPostViField::rgba8888(
                ViPresentation {
                    noise_seed: t,
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                    ..Default::default()
                },
                0,
                0,
                Vec::new(),
            )
            .unwrap();
            f.set_presentation_geometry(Err(PresentationGeometryUnavailable::UnsupportedScanout));
            f
        };
        let refused_before = buffer.coverage().refused_fields;
        for _ in 0..6 {
            tick += 10;
            ordinal += 1;
            let b = blank(tick);
            let choice = buffer.select(
                Some((&b, ordinal)),
                None,
                2,
                1,
                CameraAspect::Original,
                10,
            );
            assert!(matches!(choice, FrameChoice::Current));
            assert_eq!(buffer.recovery.required, PRIME);
        }
        assert_eq!(
            buffer.coverage().refused_fields,
            refused_before,
            "blanked osViBlack fields must record as Suppressed, never Refused"
        );

        // Resuming real fields recovers in exactly PRIME (8) fields, not RECOVER (20+).
        tick += 10;
        ordinal += 1;
        prev = field(tick);
        assert!(matches!(
            buffer.select(Some((&prev, ordinal)), None, 2, 1, CameraAspect::Original, 10),
            FrameChoice::Current
        ));
        for i in 1..=u64::from(PRIME) {
            tick += 10;
            ordinal += 1;
            let cur = field(tick);
            let choice = buffer.select(
                Some((&cur, ordinal)),
                Some(complete(&prev)),
                2,
                1,
                CameraAspect::Original,
                10,
            );
            assert_eq!(enhanced(&choice), i == u64::from(PRIME));
            prev = cur;
        }
        assert_eq!(buffer.recovery.required, PRIME);

        // Clean video-mode resize (3x2 -> 4x2) also recovers in PRIME without backoff.
        let resized = |t: u64| {
            let mut pres = field(t).presentation();
            let mut words = pres.scanout.registers().unwrap().words();
            words[9] = 4;
            pres.scanout = ViScanoutState::Registers(ViScanoutRegisters::from_words(words));
            let mut f = PresentedPostViField::rgba8888(pres, 4, 2, vec![1; 32]).unwrap();
            f.set_presentation_geometry(Err(PresentationGeometryUnavailable::Pending));
            f
        };
        let complete_resized = |f: &PresentedPostViField| {
            let mut copy = f.share_native_field();
            copy.set_presentation_geometry(Ok(
                PresentationGeometry::rgba8888(0, 2, 8, 4, vec![1; 128]).unwrap()
            ));
            copy
        };
        tick += 10;
        ordinal += 1;
        let first_r = resized(tick);
        assert!(matches!(
            buffer.select(
                Some((&first_r, ordinal)),
                Some(complete(&prev)),
                2,
                1,
                CameraAspect::Original,
                10
            ),
            FrameChoice::Current
        ));
        assert_eq!(buffer.recovery.required, PRIME);
        prev = first_r;
        for i in 1..=u64::from(PRIME) {
            tick += 10;
            ordinal += 1;
            let cur = resized(tick);
            let choice = buffer.select(
                Some((&cur, ordinal)),
                Some(complete_resized(&prev)),
                2,
                1,
                CameraAspect::Original,
                10,
            );
            assert_eq!(enhanced(&choice), i == u64::from(PRIME));
            prev = cur;
        }
    }

    #[test]
    fn refusal_reasons_accumulate_across_session() {
        use PresentationGeometryUnavailable::{GpuRenderFailed, TimedOut, UnsupportedTask};
        let mut buffer = GeometryPlayback::default();
        let initial = field(0);
        choose(&mut buffer, &initial, None);
        let mut tick = 0u64;
        for _ in 0..PRIME {
            tick += 10;
            let next = field(tick);
            let done = buffer.due().map(complete);
            choose(&mut buffer, &next, done);
        }
        assert_eq!(buffer.enhanced, 1);

        // 1. Timed-out completion -> TimedOut refusal.
        tick += 10;
        let next = field(tick);
        choose(&mut buffer, &next, None);

        // 2. Rejected completion -> GpuRenderFailed refusal.
        tick += 10;
        let next = field(tick);
        let failed = buffer.due().map(|d| rejected(d, GpuRenderFailed));
        choose(&mut buffer, &next, failed);

        // 3. Unavailable field -> queued with UnsupportedTask, counted when popped next field.
        tick += 10;
        let mut unsupported = field(tick);
        unsupported.set_presentation_geometry(Err(UnsupportedTask));
        let done = buffer.due().map(complete);
        choose(&mut buffer, &unsupported, done);
        tick += 10;
        let after = field(tick);
        choose(&mut buffer, &after, None);

        let reasons = buffer.refusal_reasons();
        assert_eq!(reasons.get(TimedOut.label()), Some(&1));
        assert_eq!(reasons.get(GpuRenderFailed.label()), Some(&1));
        assert_eq!(reasons.get(UnsupportedTask.label()), Some(&1));
    }
}

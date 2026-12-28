//! Bounded window timing samples for the live shell's R5 feedback loop.

use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::time::Duration;

const MAX_SAMPLES: usize = 600;

/// One exact rendered cue observed only after its host presentation succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoSyncLandmark {
    pub rgba_hash: u64,
    pub occurrence: NonZeroU64,
    pub stage: fn64_abi::PresentedViFieldStage,
    pub presentation_generation: u64,
    pub swap_count: u64,
    pub retrace_at: fn64_runtime::EmulatedInstant,
    pub presented_at: std::time::Instant,
}

/// Configurable video half of the A/V synchronization probe.
///
/// Repeated images are normal during a 30 Hz game on a 60 Hz VI. Selecting an
/// explicit one-based occurrence makes the cue identity stable without
/// embedding knowledge of any title in the shell.
pub struct VideoSyncProbe {
    target_hash: u64,
    target_occurrence: NonZeroU64,
    matching_fields: u64,
    settled: bool,
}

impl VideoSyncProbe {
    /// Build from the resolved configuration. `cli.rs` did the reading; the
    /// parse rules and the "occurrence requires hash" requirement stay here.
    pub fn from_knobs(sinks: &crate::cli::SinkKnobs) -> Option<Self> {
        let Some(raw_hash) = sinks.av_sync_video_hash.as_deref() else {
            assert!(
                sinks.av_sync_video_occurrence.is_none(),
                "FN64_AV_SYNC_VIDEO_OCCURRENCE requires FN64_AV_SYNC_VIDEO_HASH"
            );
            return None;
        };
        let hexadecimal = raw_hash
            .strip_prefix("0x")
            .or_else(|| raw_hash.strip_prefix("0X"))
            .unwrap_or(raw_hash);
        let target_hash = u64::from_str_radix(hexadecimal, 16)
            .expect("FN64_AV_SYNC_VIDEO_HASH must be a hexadecimal u64");
        let target_occurrence = sinks
            .av_sync_video_occurrence
            .as_deref()
            .map(|raw| {
                raw.parse::<u64>()
                    .ok()
                    .and_then(NonZeroU64::new)
                    .expect("FN64_AV_SYNC_VIDEO_OCCURRENCE must be a nonzero decimal u64")
            })
            .unwrap_or(NonZeroU64::MIN);
        Some(Self::new(target_hash, target_occurrence))
    }

    pub const fn new(target_hash: u64, target_occurrence: NonZeroU64) -> Self {
        Self {
            target_hash,
            target_occurrence,
            matching_fields: 0,
            settled: false,
        }
    }

    /// Whether another successful presentation can still satisfy this probe.
    /// A settled probe retains its landmark but no longer demands a frame hash.
    pub const fn needs_hash(&self) -> bool {
        !self.settled
    }

    pub fn observe_successful_present(
        &mut self,
        rgba_hash: u64,
        stage: fn64_abi::PresentedViFieldStage,
        presentation_generation: u64,
        swap_count: u64,
        retrace_at: fn64_runtime::EmulatedInstant,
        presented_at: std::time::Instant,
    ) -> Option<VideoSyncLandmark> {
        if self.settled || rgba_hash != self.target_hash {
            return None;
        }
        self.matching_fields = self
            .matching_fields
            .checked_add(1)
            .expect("A/V video landmark occurrence overflow");
        if self.matching_fields != self.target_occurrence.get() {
            return None;
        }
        self.settled = true;
        Some(VideoSyncLandmark {
            rgba_hash,
            occurrence: self.target_occurrence,
            stage,
            presentation_generation,
            swap_count,
            retrace_at,
            presented_at,
        })
    }
}

/// Convert the device fabric's live VI field interval to the host deadline
/// used to inject its next interrupt. Both VI and AI derive from the same
/// typed television clock; rounding once at the wall-clock edge keeps that
/// authority instead of replacing it with a nominal host refresh constant.
pub fn vi_field_wall_duration(field_cycles: u64) -> Duration {
    emulated_duration_to_wall(fn64_runtime::Cycles::new(field_cycles))
}

fn emulated_duration_to_wall(cycles: fn64_runtime::Cycles) -> Duration {
    assert!(cycles.get() != 0, "emulated wall duration must be nonzero");
    const NANOS_PER_SECOND: u128 = 1_000_000_000;
    let numerator = u128::from(cycles.get()) * NANOS_PER_SECOND;
    let denominator = u128::from(fn64_runtime::CPU_CLOCK_HZ);
    let rounded = (numerator + denominator / 2) / denominator;
    Duration::from_nanos(
        u64::try_from(rounded).expect("VI wall duration exceeds std::time::Duration nanos"),
    )
}

/// Maximum time the emulator can recover by running faster. A short
/// hitch is repaid, which refills the audio ring. Without a bound, a slow scene
/// is repaid too: the game later runs above full speed for as long as it ran
/// below it, and overflows the ring while it does.
pub const MAX_CATCH_UP: Duration = Duration::from_millis(50);

/// Correspondence between the monotonic emulated master clock and host wall
/// time. Every deadline is derived from one epoch, so per-field rounding does
/// not accumulate; [`Self::forgive_lag`] is the only thing that moves it.
#[derive(Clone, Copy, Debug)]
pub struct EmulatedWallClock {
    emulated_epoch: fn64_runtime::EmulatedInstant,
    wall_epoch: std::time::Instant,
}

impl EmulatedWallClock {
    pub const fn new(
        emulated_epoch: fn64_runtime::EmulatedInstant,
        wall_epoch: std::time::Instant,
    ) -> Self {
        Self {
            emulated_epoch,
            wall_epoch,
        }
    }

    /// Write off all but [`MAX_CATCH_UP`] of the lag at a pump that starts at
    /// `now` for `deadline`. Returns whether the epoch moved.
    pub fn forgive_lag(&mut self, deadline: std::time::Instant, now: std::time::Instant) -> bool {
        let lost = now
            .saturating_duration_since(deadline)
            .saturating_sub(MAX_CATCH_UP);
        self.wall_epoch += lost;
        !lost.is_zero()
    }

    /// Re-anchor host wall time directly to the current emulated instant (used
    /// on fast-forward release so normal 1.0× pacing resumes immediately with
    /// zero lag debt or catch-up burst).
    pub fn reanchor(
        &mut self,
        emulated_now: fn64_runtime::EmulatedInstant,
        wall_now: std::time::Instant,
    ) {
        self.emulated_epoch = emulated_now;
        self.wall_epoch = wall_now;
    }

    pub fn deadline(self, target: fn64_runtime::EmulatedInstant) -> std::time::Instant {
        let elapsed = target
            .checked_duration_since(self.emulated_epoch)
            .unwrap_or_else(|| {
                panic!(
                    "emulated wall-clock target {} precedes epoch {}",
                    target, self.emulated_epoch
                )
            });
        if elapsed == fn64_runtime::Cycles::ZERO {
            return self.wall_epoch;
        }
        self.wall_epoch
            .checked_add(emulated_duration_to_wall(elapsed))
            .expect("emulated wall-clock deadline exceeds host Instant range")
    }
}

/// Typed host display presentation decision produced by [`HostDisplayPacer`].
///
/// Decouples host swapchain presentation cadence (`Native`, `30 Hz`, `60 Hz`,
/// `120 Hz`) from N64 `VI_RETRACE` / [`EmulatedWallClock`] cadence so guest
/// logic, physics, and audio remain strictly `1.0×` across every target mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPresentDecision {
    /// Submit a display presentation immediately.
    PresentNow,
    /// Defer the next display presentation until this host wall instant.
    WaitUntil(std::time::Instant),
    /// No timer-driven presentation is due; wait for the next guest VI frame.
    Idle,
}

/// Drift-free host display presentation pacer (`Native`, `30 Hz`, `60 Hz`,
/// `120 Hz`) living strictly on the window/presentation thread.
///
/// Never mutates guest timing, `VI_RETRACE`, or `fn64-audio`. Uses exact
/// rational tick offsets from an anchor instant so long runs accumulate zero
/// nanosecond rounding drift, and cleanly re-anchors on live mode transitions
/// or long host pauses (> 2 intervals).
#[derive(Debug, Clone)]
pub struct HostDisplayPacer {
    target: fn64_render_wgpu::FrameRateTarget,
    anchor: Option<std::time::Instant>,
    next_tick: u64,
    presented_ticks: u64,
    throttled_guest_frames: u64,
}

impl HostDisplayPacer {
    pub const fn new(target: fn64_render_wgpu::FrameRateTarget) -> Self {
        Self {
            target,
            anchor: None,
            next_tick: 0,
            presented_ticks: 0,
            throttled_guest_frames: 0,
        }
    }

    pub const fn target(&self) -> fn64_render_wgpu::FrameRateTarget {
        self.target
    }

    /// Live-switch target display cadence, resetting pacing phase cleanly so
    /// switching mid-gameplay (`Native <-> 30 <-> 60 <-> 120`) never bursts or
    /// stalls. Returns `true` when the target changed.
    pub fn set_target(&mut self, target: fn64_render_wgpu::FrameRateTarget) -> bool {
        if self.target == target {
            return false;
        }
        self.target = target;
        self.reset();
        true
    }

    pub fn reset(&mut self) {
        self.anchor = None;
        self.next_tick = 0;
    }

    pub const fn presented_ticks(&self) -> u64 {
        self.presented_ticks
    }

    pub const fn throttled_guest_frames(&self) -> u64 {
        self.throttled_guest_frames
    }

    fn deadline_for_tick(
        anchor: std::time::Instant,
        tick: u64,
        target_hz: u32,
    ) -> std::time::Instant {
        let hz = u128::from(target_hz);
        let nanos = (u128::from(tick) * 1_000_000_000 + hz / 2) / hz;
        anchor
            .checked_add(Duration::from_nanos(
                u64::try_from(nanos).expect("host display pacer nanos overflow"),
            ))
            .expect("host display pacer deadline exceeds host Instant range")
    }

    pub fn next_deadline(&self) -> Option<std::time::Instant> {
        let target_hz = self.target.target_hz()?;
        let anchor = self.anchor?;
        Some(Self::deadline_for_tick(anchor, self.next_tick, target_hz))
    }

    fn advance_for_present(&mut self, now: std::time::Instant, target_hz: u32) {
        self.presented_ticks = self.presented_ticks.saturating_add(1);
        let interval = self
            .target
            .nominal_frame_interval()
            .expect("non-Native target has a nominal interval");
        match self.anchor {
            None => {
                self.anchor = Some(now);
                self.next_tick = 1;
            }
            Some(anchor) => {
                let due = Self::deadline_for_tick(anchor, self.next_tick, target_hz);
                if now.saturating_duration_since(due) > interval.saturating_mul(2) {
                    // Long host stall (window drag / OS sleep): re-anchor cleanly
                    // instead of bursting stale catch-up frames.
                    self.anchor = Some(now);
                    self.next_tick = 1;
                } else {
                    self.next_tick = self.next_tick.saturating_add(1);
                    while Self::deadline_for_tick(anchor, self.next_tick, target_hz) <= now {
                        self.next_tick = self.next_tick.saturating_add(1);
                    }
                }
            }
        }
    }

    /// Decide whether a freshly arrived guest VI frame should present now or
    /// wait for the next paced host display tick.
    pub fn on_guest_frame_ready(&mut self, now: std::time::Instant) -> HostPresentDecision {
        let Some(target_hz) = self.target.target_hz() else {
            self.presented_ticks = self.presented_ticks.saturating_add(1);
            return HostPresentDecision::PresentNow;
        };
        if let Some(deadline) = self.next_deadline() {
            if now < deadline {
                self.throttled_guest_frames = self.throttled_guest_frames.saturating_add(1);
                return HostPresentDecision::WaitUntil(deadline);
            }
        }
        self.advance_for_present(now, target_hz);
        HostPresentDecision::PresentNow
    }

    /// Poll the host display schedule between guest VI frames (e.g. from
    /// `about_to_wait`). Drives `30`/`60`/`120 Hz` presentation ticks cleanly
    /// while remaining completely `Idle` in `Native` mode.
    pub fn poll_display_tick(
        &mut self,
        now: std::time::Instant,
        has_frame: bool,
    ) -> HostPresentDecision {
        if !has_frame {
            return HostPresentDecision::Idle;
        }
        let Some(target_hz) = self.target.target_hz() else {
            return HostPresentDecision::Idle;
        };
        match self.next_deadline() {
            None => {
                self.advance_for_present(now, target_hz);
                HostPresentDecision::PresentNow
            }
            Some(deadline) if now >= deadline => {
                self.advance_for_present(now, target_hz);
                HostPresentDecision::PresentNow
            }
            Some(deadline) => HostPresentDecision::WaitUntil(deadline),
        }
    }
}

/// Host-side presentation throttle active only during local offline
/// fast-forward (~30 Hz preview cadence), skipping redundant intermediate
/// presentation work without ever touching guest VI or device execution.
pub const FAST_FORWARD_PRESENT_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Debug, Default, Clone)]
pub struct FastForwardPresentGate {
    last_published: Option<std::time::Instant>,
    skipped: u64,
}

impl FastForwardPresentGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.last_published = None;
    }

    pub const fn skipped_frames(&self) -> u64 {
        self.skipped
    }

    /// Returns `true` when the completed VI field should be published to the
    /// window, or `false` when redundant presentation is skipped during
    /// fast-forward.
    pub fn should_publish(
        &mut self,
        now: std::time::Instant,
        fast_forward_active: bool,
    ) -> bool {
        if !fast_forward_active {
            self.last_published = None;
            return true;
        }
        let due = self.last_published.is_none_or(|last| {
            now.saturating_duration_since(last) >= FAST_FORWARD_PRESENT_INTERVAL
        });
        if due {
            self.last_published = Some(now);
            true
        } else {
            self.skipped = self.skipped.saturating_add(1);
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainDecision {
    Step,
    Quiescent,
}

/// Select an exact device deadline that a quiescent retrace pump must service
/// before returning, without consuming the following VI edge.
///
/// `fn64_abi::next_device_deadline` exists for this boundary: raw FullSync and
/// other mid-slice devices can schedule completion one cycle after the guest
/// blocks, while the next VI edge is still a full field away. The shell must
/// advance to that sub-field event and resume the newly-runnable guest in the
/// same pump. A deadline at the VI edge belongs to the next pump.
pub fn subfield_device_deadline(
    current: u64,
    next_device: Option<u64>,
    next_vi: u64,
) -> Option<u64> {
    next_device
        .filter(|deadline| *deadline < next_vi)
        .map(|deadline| deadline.max(current))
}

/// Whether a field ends at the VI edge its execution reaches. On the block clock
/// it ends once the work that edge woke has drained, which on the issue clock a
/// runnable idle thread never lets happen.
pub fn field_ends_at_vi_edge() -> bool {
    !fn64_abi::host_may_skip_idle_thread(fn64_runtime::OS_PRIORITY_IDLE, true)
}

/// State for exactly one host-driven VI retrace. A framebuffer swap is
/// recorded in the outcome but cannot end the drain; only an empty run queue
/// or a second consecutive turn for the idle thread is quiescence. On the issue
/// clock only the empty run queue is ([`fn64_abi::host_may_skip_idle_thread`]).
pub struct RetraceDrain {
    start_swaps: u64,
    steps: u64,
    ran_idle_thread: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetraceOutcome {
    pub swapped: bool,
    pub steps: u64,
}

impl RetraceDrain {
    pub fn new(start_swaps: u64) -> Self {
        Self {
            start_swaps,
            steps: 0,
            ran_idle_thread: false,
        }
    }

    pub fn before_step(
        &self,
        next_priority: Option<fn64_runtime::Priority>,
        guest_thread_started: bool,
    ) -> DrainDecision {
        match next_priority {
            None => DrainDecision::Quiescent,
            Some(priority)
                if fn64_abi::host_may_skip_idle_thread(priority, guest_thread_started)
                    && self.ran_idle_thread =>
            {
                DrainDecision::Quiescent
            }
            Some(_) => DrainDecision::Step,
        }
    }

    pub fn record_step(&mut self, priority: fn64_runtime::Priority, guest_thread_started: bool) {
        self.steps += 1;
        if fn64_runtime::is_idle_drain_priority(priority, guest_thread_started) {
            self.ran_idle_thread = true;
        }
    }

    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// The clock moved to a device event: the idle thread gets another turn.
    pub fn rearm_idle(&mut self) {
        self.ran_idle_thread = false;
    }

    pub fn finish(self, current_swaps: u64) -> RetraceOutcome {
        RetraceOutcome {
            swapped: current_swaps > self.start_swaps,
            steps: self.steps,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimingStats {
    pub samples: usize,
    pub median_ms: f64,
    pub p95_ms: f64,
    /// The tail percentile and the outright worst sample in the window.
    ///
    /// "Guaranteed 60fps" is a bound on the WORST frame, not on the average
    /// one: a run whose median is 8 ms and whose max is 45 ms misses the bar
    /// on every frame that took 45 ms, and neither the median nor p95 shows
    /// it. `max_ms` is the only statistic here that can falsify the claim,
    /// and `p99_ms` says whether a breach is a lone outlier or routine.
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl TimingStats {
    /// Whether every sample in this window fit inside one 60 Hz frame
    /// (16.667 ms). Worst-case, per the acceptance bar -- not the mean.
    pub fn holds_60fps(&self) -> bool {
        self.max_ms <= 1000.0 / 60.0
    }
}

#[derive(Default)]
pub struct TimingWindow {
    samples: VecDeque<Duration>,
}

impl TimingWindow {
    pub fn record(&mut self, duration: Duration) {
        if self.samples.len() == MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(duration);
    }

    /// Summarize and clear the current observation window. Nearest-rank
    /// percentiles keep the result deterministic and make a single slow frame
    /// visible in p95 once the window contains at least 20 samples.
    pub fn take_stats(&mut self) -> Option<TimingStats> {
        if self.samples.is_empty() {
            return None;
        }
        let mut milliseconds: Vec<f64> = self
            .samples
            .drain(..)
            .map(|duration| duration.as_secs_f64() * 1000.0)
            .collect();
        milliseconds.sort_by(f64::total_cmp);
        Some(TimingStats {
            samples: milliseconds.len(),
            median_ms: nearest_rank(&milliseconds, 50),
            p95_ms: nearest_rank(&milliseconds, 95),
            p99_ms: nearest_rank(&milliseconds, 99),
            max_ms: *milliseconds
                .last()
                .expect("the empty window returned early above"),
        })
    }
}

fn nearest_rank(sorted: &[f64], percentile: usize) -> f64 {
    let rank = (percentile * sorted.len()).div_ceil(100);
    sorted[rank.saturating_sub(1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_pacing_uses_the_programmed_vi_field_not_a_nominal_sixty_hz_constant() {
        assert_eq!(
            vi_field_wall_duration(1_567_042),
            Duration::from_nanos(16_715_115)
        );
        assert_eq!(
            vi_field_wall_duration(fn64_runtime::TvType::Pal.nominal_field_cycles()),
            Duration::from_millis(20)
        );
    }

    #[test]
    fn emulated_wall_clock_maps_absolute_cycles_without_per_field_drift() {
        let wall = std::time::Instant::now();
        let clock = EmulatedWallClock::new(fn64_runtime::EmulatedInstant::new(10), wall);

        assert_eq!(
            clock.deadline(fn64_runtime::EmulatedInstant::new(10)),
            wall
        );
        assert_eq!(
            clock
                .deadline(fn64_runtime::EmulatedInstant::new(13))
                .duration_since(wall),
            Duration::from_nanos(32),
            "three master cycles are rounded once from the fixed epoch"
        );
        assert_eq!(
            clock
                .deadline(fn64_runtime::EmulatedInstant::new(
                    10 + fn64_runtime::CPU_CLOCK_HZ,
                ))
                .duration_since(wall),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn a_hitch_is_repaid_in_full_and_a_slow_scene_only_up_to_the_bound() {
        let wall = std::time::Instant::now();
        let field = fn64_runtime::EmulatedInstant::new(0);
        let mut clock = EmulatedWallClock::new(field, wall);

        assert!(!clock.forgive_lag(clock.deadline(field), wall + MAX_CATCH_UP));
        assert_eq!(clock.deadline(field), wall);
        assert!(!clock.forgive_lag(wall + Duration::from_millis(1), wall), "early pump");
        assert_eq!(clock.deadline(field), wall);

        let now = wall + Duration::from_secs(3);
        assert!(clock.forgive_lag(clock.deadline(field), now));
        assert_eq!(clock.deadline(field), now - MAX_CATCH_UP);
    }

    #[test]
    #[should_panic(expected = "precedes epoch")]
    fn emulated_wall_clock_rejects_regressing_targets() {
        EmulatedWallClock::new(
            fn64_runtime::EmulatedInstant::new(10),
            std::time::Instant::now(),
        )
        .deadline(fn64_runtime::EmulatedInstant::new(9));
    }

    #[test]
    fn video_sync_probe_binds_the_selected_repeat_to_its_vi_edge_and_successful_present() {
        let mut probe = VideoSyncProbe::new(0x1234, NonZeroU64::new(2).unwrap());
        assert!(probe.needs_hash());
        let wall = std::time::Instant::now();
        assert_eq!(
            probe.observe_successful_present(
                0x1234,
                fn64_abi::PresentedViFieldStage::PostVi,
                7,
                9,
                fn64_runtime::EmulatedInstant::new(100),
                wall,
            ),
            None,
            "the first repeated field is not the selected occurrence"
        );
        assert_eq!(
            probe.observe_successful_present(
                0xbeef,
                fn64_abi::PresentedViFieldStage::PostVi,
                8,
                10,
                fn64_runtime::EmulatedInstant::new(200),
                wall + Duration::from_millis(1),
            ),
            None,
            "unrelated frames do not advance the occurrence"
        );
        let selected_wall = wall + Duration::from_millis(2);
        assert_eq!(
            probe.observe_successful_present(
                0x1234,
                fn64_abi::PresentedViFieldStage::PostVi,
                9,
                11,
                fn64_runtime::EmulatedInstant::new(300),
                selected_wall,
            ),
            Some(VideoSyncLandmark {
                rgba_hash: 0x1234,
                occurrence: NonZeroU64::new(2).unwrap(),
                stage: fn64_abi::PresentedViFieldStage::PostVi,
                presentation_generation: 9,
                swap_count: 11,
                retrace_at: fn64_runtime::EmulatedInstant::new(300),
                presented_at: selected_wall,
            })
        );
        assert!(!probe.needs_hash());
        assert_eq!(
            probe.observe_successful_present(
                0x1234,
                fn64_abi::PresentedViFieldStage::PostVi,
                10,
                12,
                fn64_runtime::EmulatedInstant::new(400),
                wall + Duration::from_millis(3),
            ),
            None,
            "a settled cue cannot be rebound to a later field"
        );
    }

    #[test]
    fn reports_nearest_rank_median_and_p95_then_clears() {
        let mut window = TimingWindow::default();
        for milliseconds in 1..=20 {
            window.record(Duration::from_millis(milliseconds));
        }

        assert_eq!(
            window.take_stats(),
            Some(TimingStats {
                samples: 20,
                median_ms: 10.0,
                p95_ms: 19.0,
                p99_ms: 20.0,
                max_ms: 20.0,
            })
        );
        assert_eq!(window.take_stats(), None);
    }

    /// The worst-case bar cannot be read off the median or p95: this window is
    /// comfortably fast by both and still misses 60fps on one frame in fifty.
    #[test]
    fn a_single_long_frame_fails_the_60fps_bound_while_median_and_p95_stay_fast()
    {
        let mut window = TimingWindow::default();
        for _ in 0..49 {
            window.record(Duration::from_millis(8));
        }
        window.record(Duration::from_millis(45));

        let stats = window.take_stats().expect("50 samples recorded");
        assert_eq!(stats.median_ms, 8.0);
        assert_eq!(stats.p95_ms, 8.0, "p95 cannot see one frame in fifty");
        assert_eq!(stats.max_ms, 45.0);
        assert!(
            !stats.holds_60fps(),
            "a 45 ms frame misses the worst-case 60fps bar"
        );
    }

    #[test]
    fn a_window_entirely_inside_one_field_holds_the_bound() {
        let mut window = TimingWindow::default();
        for _ in 0..50 {
            window.record(Duration::from_micros(16_000));
        }

        let stats = window.take_stats().expect("50 samples recorded");
        assert_eq!(stats.max_ms, 16.0);
        assert!(stats.holds_60fps(), "16.0 ms fits inside a 16.667 ms field");
    }

    #[test]
    fn remains_bounded_to_the_latest_samples() {
        let mut window = TimingWindow::default();
        for milliseconds in 0..=MAX_SAMPLES {
            window.record(Duration::from_millis(milliseconds as u64));
        }

        let stats = window.take_stats().unwrap();
        assert_eq!(stats.samples, MAX_SAMPLES);
        assert_eq!(stats.median_ms, 300.0);
        assert_eq!(stats.p95_ms, 570.0);
        assert_eq!(stats.p99_ms, 594.0);
        assert_eq!(
            stats.max_ms, 600.0,
            "the oldest sample is evicted, so the window's max is the newest"
        );
    }

    #[test]
    fn framebuffer_swap_is_observed_without_ending_the_retrace_drain() {
        let mut drain = RetraceDrain::new(10);

        assert_eq!(drain.before_step(Some(20), true), DrainDecision::Step);
        drain.record_step(20, true); // this step produced swap 11

        assert_eq!(
            drain.before_step(Some(10), true),
            DrainDecision::Step,
            "same-retrace work after a swap must run before time advances"
        );
        drain.record_step(10, true);
        assert_eq!(drain.before_step(Some(0), true), DrainDecision::Step);
        drain.record_step(0, true);
        assert_eq!(drain.before_step(Some(0), true), DrainDecision::Quiescent);

        assert_eq!(
            drain.finish(11),
            RetraceOutcome {
                swapped: true,
                steps: 3,
            }
        );
    }

    #[test]
    fn retrace_drain_quiesces_bootstrap_spin_after_guest_thread_handoff() {
        let mut boot_drain = RetraceDrain::new(0);
        for _ in 0..4 {
            assert_eq!(
                boot_drain.before_step(Some(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY), false),
                DrainDecision::Step,
                "active pre-scheduler boot() must not quiesce across checkpoints"
            );
            boot_drain.record_step(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY, false);
        }

        let mut post_handoff = RetraceDrain::new(0);
        assert_eq!(
            post_handoff.before_step(Some(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY), true),
            DrainDecision::Step
        );
        post_handoff.record_step(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY, true);
        assert_eq!(
            post_handoff.before_step(Some(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY), true),
            DrainDecision::Quiescent,
            "resurfaced post-osStartThread bootstrap spin must quiesce after one turn"
        );
    }

    #[cfg(feature = "runtime-rom")]
    #[test]
    fn a_field_ends_at_the_vi_edge_on_the_issue_clock_only() {
        assert!(!field_ends_at_vi_edge());
        fn64_abi::select_issue_clock_for_tests();
        assert!(field_ends_at_vi_edge());
    }

    /// Quiescence lets the pump jump to the next device event. A Compare due on
    /// the way would then be seen at that event.
    #[cfg(feature = "runtime-rom")]
    #[test]
    fn s4_a_runnable_idle_thread_keeps_the_cpu_on_the_issue_clock() {
        fn64_abi::select_issue_clock_for_tests();
        let mut drain = RetraceDrain::new(0);
        for (priority, started) in [(0, true), (fn64_runtime::BOOTSTRAP_THREAD_PRIORITY, true)] {
            for turn in 0..3 {
                assert_eq!(
                    drain.before_step(Some(priority), started),
                    DrainDecision::Step,
                    "priority {priority}, turn {turn}"
                );
                drain.record_step(priority, started);
            }
        }
        assert_eq!(drain.before_step(None, true), DrainDecision::Quiescent);
    }

    /// The live raw-DPC path schedules FullSync completion one cycle after
    /// synchronous renderer publication. Rounding that deadline up to the next
    /// VI pump inserts an entire field between DP completion and the scheduler
    /// wake, turning WM2000's two-field frame into the measured three-pump
    /// 3.5/4.4/33 ms rhythm.
    #[test]
    fn a_quiescent_pump_services_full_sync_before_the_next_vi_edge() {
        let current = 10_000;
        let next_vi = 20_000;

        assert_eq!(
            subfield_device_deadline(current, Some(current + 1), next_vi),
            Some(current + 1),
            "the one-cycle DP completion must remain in this retrace pump"
        );
        assert_eq!(
            subfield_device_deadline(current, Some(next_vi), next_vi),
            None,
            "the following VI edge starts the next retrace pump"
        );
    }

    #[test]
    fn host_display_pacer_native_passes_through_without_timer_wakes() {
        let mut pacer = HostDisplayPacer::new(fn64_render_wgpu::FrameRateTarget::Native);
        let t0 = std::time::Instant::now();
        assert_eq!(pacer.on_guest_frame_ready(t0), HostPresentDecision::PresentNow);
        assert_eq!(pacer.poll_display_tick(t0 + Duration::from_millis(8), true), HostPresentDecision::Idle);
        assert_eq!(pacer.next_deadline(), None);
        assert_eq!(pacer.presented_ticks(), 1);
        assert_eq!(pacer.throttled_guest_frames(), 0);
    }

    #[test]
    fn host_display_pacer_caps_60hz_guest_to_exact_30hz_while_guest_clock_stays_1x() {
        let wall0 = std::time::Instant::now();
        let guest_clock = EmulatedWallClock::new(fn64_runtime::EmulatedInstant::new(0), wall0);
        let mut pacer = HostDisplayPacer::new(fn64_render_wgpu::FrameRateTarget::Hz30);

        // Simulate 60 NTSC VI fields (1.0 second of exact 1.0x guest time).
        let field_cycles = fn64_runtime::TvType::Ntsc.nominal_field_cycles();
        let mut presented = 0u64;
        for field in 0..60u64 {
            let guest_now = guest_clock.deadline(fn64_runtime::EmulatedInstant::new(
                field * field_cycles,
            ));
            if pacer.on_guest_frame_ready(guest_now) == HostPresentDecision::PresentNow {
                presented += 1;
            }
        }
        // Guest elapsed time is still exactly 1.0x (~1.0s over 60 NTSC fields),
        // while host presentation cleanly capped to 30 frames.
        assert_eq!(presented, 30);
        assert_eq!(pacer.throttled_guest_frames(), 30);
    }

    #[test]
    fn host_display_pacer_120hz_is_drift_free_and_live_mode_switches_reset_phase() {
        use fn64_render_wgpu::FrameRateTarget;
        let t0 = std::time::Instant::now();
        let mut pacer = HostDisplayPacer::new(FrameRateTarget::Hz120);
        assert_eq!(pacer.on_guest_frame_ready(t0), HostPresentDecision::PresentNow);

        // Advance through 120 host ticks: deadline #120 must land at exact 1.000000000s.
        let mut deadline = pacer.next_deadline().expect("120 Hz has deadline");
        for _ in 1..120 {
            assert_eq!(
                pacer.poll_display_tick(deadline, true),
                HostPresentDecision::PresentNow
            );
            deadline = pacer.next_deadline().expect("next 120 Hz deadline");
        }
        assert_eq!(
            deadline.duration_since(t0),
            Duration::from_secs(1),
            "120 host ticks at 120 Hz must land at exact 1.0s with zero cumulative drift"
        );

        // Live mid-gameplay transitions reset anchor cleanly without bursting.
        assert!(pacer.set_target(FrameRateTarget::Hz60));
        assert_eq!(pacer.next_deadline(), None);
        assert!(!pacer.set_target(FrameRateTarget::Hz60));
        assert_eq!(
            pacer.poll_display_tick(deadline + Duration::from_millis(5), true),
            HostPresentDecision::PresentNow
        );
        // Long pause (> 2 intervals) re-anchors cleanly rather than bursting.
        let after_pause = deadline + Duration::from_secs(2);
        assert_eq!(
            pacer.poll_display_tick(after_pause, true),
            HostPresentDecision::PresentNow
        );
        assert_eq!(
            pacer.poll_display_tick(after_pause + Duration::from_millis(1), true),
            HostPresentDecision::WaitUntil(pacer.next_deadline().unwrap())
        );

        // Switching back to Native disables timer ticks immediately.
        assert!(pacer.set_target(FrameRateTarget::Native));
        assert_eq!(
            pacer.poll_display_tick(after_pause + Duration::from_millis(50), true),
            HostPresentDecision::Idle
        );
    }

    #[test]
    fn f7_fast_forward_reanchor_prevents_catchup_burst_and_resumes_exact_1x_pacing() {
        let wall0 = std::time::Instant::now();
        let field_cycles = fn64_runtime::TvType::Ntsc.nominal_field_cycles();
        let mut clock = EmulatedWallClock::new(fn64_runtime::EmulatedInstant::new(0), wall0);

        // Simulate 120 emulated fields (~2.0 s of guest time) completed in only
        // 50 ms of host wall time while fast-forward was held.
        let after_ff_emulated = fn64_runtime::EmulatedInstant::new(120 * field_cycles);
        let release_wall = wall0 + Duration::from_millis(50);

        // Without re-anchoring, the next deadline would be ~1.95 s in the future
        // (stalling playback) or lag debt would corrupt pacing; re-anchoring
        // resets the epoch cleanly to (after_ff_emulated, release_wall).
        clock.reanchor(after_ff_emulated, release_wall);

        let next_field = fn64_runtime::EmulatedInstant::new(121 * field_cycles);
        let next_deadline = clock.deadline(next_field);
        assert_eq!(
            next_deadline.duration_since(release_wall),
            vi_field_wall_duration(field_cycles),
            "first normal field after fast-forward release must wait exactly one field interval"
        );
        // No lag debt or catch-up burst at release.
        assert!(!clock.forgive_lag(next_deadline, release_wall));
    }

    #[test]
    fn f7_fast_forward_present_gate_skips_redundant_presents_and_flushes_on_release() {
        let mut gate = FastForwardPresentGate::new();
        let t0 = std::time::Instant::now();

        // First field during FF publishes; rapid subsequent fields within 33 ms skip.
        assert!(gate.should_publish(t0, true));
        for ms in [2, 5, 10, 20, 32] {
            assert!(!gate.should_publish(t0 + Duration::from_millis(ms), true));
        }
        assert_eq!(gate.skipped_frames(), 5);

        // After 33 ms, one visual update publishes.
        assert!(gate.should_publish(t0 + FAST_FORWARD_PRESENT_INTERVAL, true));

        // On release, the very next field publishes immediately even 1 ms later.
        assert!(gate.should_publish(
            t0 + FAST_FORWARD_PRESENT_INTERVAL + Duration::from_millis(1),
            false
        ));
    }

    #[test]
    fn f7_deterministic_poll_equivalence_under_fast_forward_vs_normal_pacing() {
        use crate::emulation_session::{
            run_paced, EmulationEndpoint, EmulationSession, Flow, PacedEmulator, Schedule,
        };
        use fn64_runtime::{ContInput, EmulatedInstant, PifModel, PortState};
        use std::sync::Arc;

        // Drive the real `run_paced` loop + `EmulatedWallClock` + `FastForwardLatch` +
        // `FastForwardPresentGate` + `RetraceDrain` + `PifModel` across 24 VI fields
        // under (a) normal 1x wall pacing and (b) hold-to-fast-forward (fields 6..18
        // relaxed via `Schedule::Now`, then wall-clock re-anchored on release at field 18).
        // Guest poll bytes, RetraceDrain outcomes, and final emulated clock at the exact
        // same guest boundary must be bit-identical.
        let field_cycles = 93_750u64; // 1 ms emulated test slice so 24 normal fields run fast
        let scripted_polls: Vec<ContInput> = (0..24u64)
            .map(|field| ContInput {
                button: if field % 3 == 0 { 0x8000 } else { 0x4000 },
                stick_x: ((field as i8).wrapping_mul(7)) % 80,
                stick_y: -(((field as i8).wrapping_mul(5)) % 80),
            })
            .collect();

        struct PollPacedRunner {
            scripted: Vec<ContInput>,
            field_cycles: u64,
            field: usize,
            emu_now: EmulatedInstant,
            clock: EmulatedWallClock,
            ff_enabled: bool,
            ff_active: bool,
            gate: FastForwardPresentGate,
            pif: PifModel,
            observed: Vec<(u64, [u8; 4], RetraceOutcome)>,
            presents: u64,
            reanchored_at_release: bool,
        }

        impl PacedEmulator<(), (), ()> for PollPacedRunner {
            fn schedule(&mut self) -> Schedule {
                if self.field >= self.scripted.len() {
                    return Schedule::Idle;
                }
                let want_ff = self.ff_enabled && (6..18).contains(&self.field);
                let now = std::time::Instant::now();
                if want_ff != self.ff_active {
                    self.ff_active = want_ff;
                    if !want_ff {
                        self.clock.reanchor(self.emu_now, now);
                        self.gate.reset();
                        self.reanchored_at_release = true;
                    }
                }
                if self.ff_active {
                    Schedule::Now
                } else {
                    let next_vi = EmulatedInstant::new(self.emu_now.get() + self.field_cycles);
                    Schedule::At(self.clock.deadline(next_vi))
                }
            }

            fn pump(&mut self, endpoint: &EmulationEndpoint<(), (), ()>) -> Flow {
                let ff_latch = endpoint.fast_forward();
                ff_latch.set_requested(self.ff_active);
                ff_latch.set_active(self.ff_active);

                let input = self.scripted[self.field];
                self.pif.set_input(0, input);
                let mut drain = RetraceDrain::new(self.field as u64);
                assert_eq!(drain.before_step(Some(10), true), DrainDecision::Step);
                drain.record_step(10, true);
                assert_eq!(drain.before_step(None, true), DrainDecision::Quiescent);
                let outcome = drain.finish(self.field as u64 + 1);

                self.emu_now = EmulatedInstant::new(self.emu_now.get() + self.field_cycles);
                let read_bytes = self.pif.read_data_response(0);
                self.observed.push((self.emu_now.get(), read_bytes, outcome));

                if self
                    .gate
                    .should_publish(std::time::Instant::now(), self.ff_active)
                {
                    self.presents += 1;
                }
                self.field += 1;
                if self.field >= self.scripted.len() {
                    Flow::Exit
                } else {
                    Flow::Continue
                }
            }

            fn command(&mut self, _: &EmulationEndpoint<(), (), ()>, _: ()) -> Flow {
                Flow::Continue
            }
        }

        let run_case = |ff_enabled: bool| {
            let scripted = scripted_polls.clone();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let session = EmulationSession::<(), (), (), _>::spawn(
                Arc::new(|_| {}),
                move |mut endpoint| {
                    endpoint.announce_ready(());
                    let mut pif = PifModel::new();
                    pif.set_port_state(0, PortState::StandardControllerRumblePak);
                    let mut runner = PollPacedRunner {
                        scripted,
                        field_cycles,
                        field: 0,
                        emu_now: EmulatedInstant::new(0),
                        clock: EmulatedWallClock::new(
                            EmulatedInstant::new(0),
                            std::time::Instant::now(),
                        ),
                        ff_enabled,
                        ff_active: false,
                        gate: FastForwardPresentGate::new(),
                        pif,
                        observed: Vec::new(),
                        presents: 0,
                        reanchored_at_release: false,
                    };
                    run_paced(&mut runner, &endpoint);
                    let _ = done_tx.send(());
                    (
                        runner.emu_now,
                        runner.observed,
                        runner.presents,
                        runner.gate.skipped_frames(),
                        runner.reanchored_at_release,
                    )
                },
            )
            .unwrap();
            session.wait_ready().unwrap();
            // Wait for `run_paced` to finish all 24 fields before `join()` drops the command channel.
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("paced runner must complete all scripted fields");
            session.join().unwrap()
        };

        let (normal_emu, normal_obs, normal_presents, normal_skipped, normal_reanchored) =
            run_case(false);
        let (ff_emu, ff_obs, ff_presents, ff_skipped, ff_reanchored) = run_case(true);

        assert_eq!(normal_obs.len(), scripted_polls.len());
        assert_eq!(ff_emu, normal_emu, "emulated boundary must be bit-identical");
        assert_eq!(
            ff_obs, normal_obs,
            "every PIF poll response and RetraceDrain outcome must be bit-identical"
        );
        assert_eq!(normal_skipped, 0);
        assert!(
            ff_skipped > 0 && ff_presents < normal_presents,
            "fast-forward must skip redundant presentations ({ff_presents} < {normal_presents}, skipped={ff_skipped})"
        );
        assert!(!normal_reanchored && ff_reanchored);
    }
}

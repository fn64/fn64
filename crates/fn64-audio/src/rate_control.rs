//! Dynamic rate control: hold the host ring near a target depth by playing
//! guest audio very slightly fast or slow.
//!
//! Guest production follows the emulated clock as the host manages to run it;
//! consumption follows the audio device's crystal. Without a control loop the
//! ring drifts to empty or full, and both ends are audible. The controller sees
//! the ring depth once per AI DMA and returns the correction for the
//! producer-side resampler. It never touches guest time.
//!
//! Depth `f` obeys `f' = u - d` (seconds per second), with `u` the correction
//! and `d` the mismatch, so a critically damped PI loop removes any constant
//! mismatch inside its range. A mismatch outside it, such as a game that misses
//! its frame rate, moves the ring to a threshold where [`splice_for`] asks for
//! pitch-preserving stretch instead.
//!
//! Under `Safe`, a long DMA can hide a stall from the post-push thresholds. Count
//! the frames consumed since the last push, including any prior splice.
//! Require a late arrival corroborated by excess drain, a previously
//! steady cadence or a delay of more than a third of a DMA.
//! On a warning, repeat up to twelve best-matching periods without a quality
//! floor until reaching target plus 4/3 of a DMA or the squeeze threshold.
//! Retire the extra periods on catch-up with good matches only. Idle silence,
//! startup and preset changes break the cadence history.

use crate::time_splice::{MatchPolicy, TimeSplicer};
use crate::{ChannelCount, HostSampleRateHz};

/// Host audio queue target preset. Host-delivery only — never touches guest AI
/// timing, DMA pacing, or determinism.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioLatencyPreset {
    /// Conservative baseline: 80 ms host queue target (identical to the
    /// historical default) with wide jitter headroom.
    #[default]
    Safe = 0,
    /// Lower-latency host queue target: 40 ms target depth with tighter splice
    /// and reprime thresholds for responsive playback on steady hosts.
    Low = 1,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AudioLatencyParams {
    pub(crate) target_depth_secs: f64,
    pub(crate) stretch_below_secs: f64,
    pub(crate) urgent_below_secs: f64,
    pub(crate) squeeze_above_secs: f64,
    pub(crate) warmup_floor_ms: usize,
    pub(crate) declick_reprime_ms: usize,
}

impl AudioLatencyPreset {
    pub(crate) const fn encode(self) -> u8 {
        self as u8
    }

    pub(crate) fn decode(value: u8) -> Self {
        match value {
            0 => Self::Safe,
            1 => Self::Low,
            other => panic!("invalid audio latency preset encoding {other}"),
        }
    }

    pub(crate) const fn params(self) -> AudioLatencyParams {
        match self {
            Self::Safe => AudioLatencyParams {
                target_depth_secs: SAFE_TARGET_DEPTH_SECS,
                stretch_below_secs: SAFE_STRETCH_BELOW_SECS,
                urgent_below_secs: SAFE_URGENT_BELOW_SECS,
                squeeze_above_secs: SAFE_SQUEEZE_ABOVE_SECS,
                warmup_floor_ms: 75,
                declick_reprime_ms: 50,
            },
            Self::Low => AudioLatencyParams {
                target_depth_secs: 0.040,
                stretch_below_secs: 0.032,
                urgent_below_secs: 0.022,
                squeeze_above_secs: 0.075,
                warmup_floor_ms: 35,
                declick_reprime_ms: 25,
            },
        }
    }

    pub const fn target_depth_ms(self) -> u32 {
        match self {
            Self::Safe => 80,
            Self::Low => 40,
        }
    }

    pub const fn warmup_floor_ms(self) -> usize {
        self.params().warmup_floor_ms
    }

    pub const fn declick_reprime_ms(self) -> usize {
        self.params().declick_reprime_ms
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Low => "low",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Safe => "Safe",
            Self::Low => "Low",
        }
    }
}

/// Safe baseline ring depth the controller holds, midway between DMA arrivals.
/// Measured arrival gaps of a full-speed game reach 54 ms.
const SAFE_TARGET_DEPTH_SECS: f64 = 0.080;
/// Pitch stays within 17 cents. [`splice_for`] covers larger mismatches.
const MAX_CORRECTION: f64 = 0.01;
const SMOOTHING_SECS: f64 = 0.15;
/// `2w` and `w^2` for `w = 0.3 rad/s`.
const PROPORTIONAL: f64 = 0.6;
const INTEGRAL: f64 = 0.09;

/// Safe baseline: a DMA must leave at least this much queued, or periods are repeated.
const SAFE_STRETCH_BELOW_SECS: f64 = 0.065;
/// Safe baseline: below this the next long arrival gap is a dropout.
const SAFE_URGENT_BELOW_SECS: f64 = 0.045;
/// Safe baseline: a DMA that leaves more than this queued skips a period.
const SAFE_SQUEEZE_ABOVE_SECS: f64 = 0.130;

/// What the splicer should do to the DMA about to be queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Splice {
    Keep,
    Stretch(MatchPolicy),
    Squeeze(MatchPolicy),
}

/// Judge the depth the ring will have once this DMA is queued.
fn splice_for(depth_after: usize, rate: HostSampleRateHz, params: AudioLatencyParams) -> Splice {
    let depth = depth_after as f64 / f64::from(rate.get());
    if depth < params.urgent_below_secs {
        Splice::Stretch(MatchPolicy::Any)
    } else if depth < params.stretch_below_secs {
        Splice::Stretch(MatchPolicy::GoodOnly)
    } else if depth > params.squeeze_above_secs {
        Splice::Squeeze(MatchPolicy::GoodOnly)
    } else {
        Splice::Keep
    }
}

/// Output frames produced per nominal output frame, in parts per million.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RateCorrection(u32);

impl RateCorrection {
    pub(crate) const PARTS: u32 = 1_000_000;
    pub(crate) const UNITY: Self = Self(Self::PARTS);

    pub(crate) fn from_ratio(ratio: f64) -> Self {
        Self((ratio * f64::from(Self::PARTS)).round() as u32)
    }

    pub(crate) const fn parts(self) -> u32 {
        self.0
    }
}

impl Default for RateCorrection {
    fn default() -> Self {
        Self::UNITY
    }
}

#[derive(Debug, Default)]
struct DmaCadence {
    previous: Option<(std::time::Instant, usize, usize)>,
    on_time: u8,
}

impl DmaCadence {
    fn late(&mut self, now: std::time::Instant, depth: usize, rate: HostSampleRateHz) -> bool {
        let Some((last, queued, frames)) = self.previous.take() else {
            self.on_time = 0;
            return false;
        };
        let consumed = queued.saturating_sub(depth);
        let elapsed = now.saturating_duration_since(last).as_secs_f64() * f64::from(rate.get());
        let tolerance = frames as f64 / 16.0;
        let deviation = elapsed - frames as f64;
        let steady = self.on_time >= 3;
        self.on_time = if deviation.abs() <= tolerance {
            self.on_time.saturating_add(1)
        } else {
            0
        };
        // A punctual DMA can straddle two device pulls. The apparent
        // drain alone cannot distinguish that from a delayed producer.
        let long_gap = frames + frames / 3;
        deviation > tolerance && (consumed > long_gap || elapsed > long_gap as f64 || steady)
    }
}

/// Producer-side owner of everything that keeps one host ring from running
/// empty or full.
#[derive(Debug, Default)]
pub(crate) struct RingDepthControl {
    preset: AudioLatencyPreset,
    rate: RateController,
    correction: RateCorrection,
    splicer: Option<TimeSplicer>,
    cadence: DmaCadence,
    recovery_frames: usize,
    pub(crate) last_correction_ppm: Option<u32>,
    pub(crate) inserted_ns: u64,
    pub(crate) removed_ns: u64,
}

impl RingDepthControl {
    /// Switch the active host queue target preset live without discarding the
    /// integral clock-skew estimate or splicer history.
    pub(crate) fn set_preset(&mut self, preset: AudioLatencyPreset) {
        if self.preset != preset {
            self.preset = preset;
            self.rate.smoothed_error = None;
            self.cadence = DmaCadence::default();
            self.recovery_frames = 0;
        }
    }

    /// Correction the resampler applies to the next DMA.
    pub(crate) fn correction(&self) -> RateCorrection {
        self.correction
    }

    /// Splice one resampled DMA if the ring needs it and update the correction
    /// for the next. `depth` is the ring depth in frames, or `None` while the
    /// device is not draining it. Returns how far the DMA's own samples moved,
    /// in sample slots.
    pub(crate) fn steer(
        &mut self,
        dma: &mut Vec<i16>,
        depth: Option<usize>,
        channels: ChannelCount,
        host_rate: HostSampleRateHz,
        arrival: Option<std::time::Instant>,
    ) -> isize {
        const MAX_NORMAL_SPLICES: usize = 3;
        const MAX_URGENT_SPLICES: usize = 5;
        const MAX_BURST_SPLICES: usize = 12;
        let params = self.preset.params();
        let slots = channels.as_usize();
        let splicer = self
            .splicer
            .get_or_insert_with(|| TimeSplicer::new(channels, host_rate));
        self.last_correction_ppm = Some(self.correction.parts());
        let mut added = 0;
        let mut removed = 0;
        // On Low, normal scheduling jitter can cross the cadence tolerance
        // and a burst would defeat the preset's short queue.
        let arrival = arrival.filter(|_| self.preset == AudioLatencyPreset::Safe);
        if arrival.is_none() || depth.is_none() {
            self.cadence = DmaCadence::default();
            self.recovery_frames = 0;
        }
        if let Some(depth) = depth {
            self.correction = self
                .rate
                .observe(depth, dma.len() / slots, host_rate, params.target_depth_secs);
            let rate = f64::from(host_rate.get());
            let target = (params.target_depth_secs * rate) as usize;
            let frames = dma.len() / slots;
            let late = arrival.is_some_and(|now| self.cadence.late(now, depth, host_rate));
            // The next pull may be imminent even when measured drain was
            // small. Allow the same third-DMA margin for pull alignment.
            let recovery = (target + frames + frames / 3)
                .min((params.squeeze_above_secs * rate) as usize);
            let burst = late && frames >= target / 3 && depth > 0 && depth + frames < recovery;
            let caught_up = self.recovery_frames > 0 && depth > target;
            let limit = if burst { MAX_BURST_SPLICES } else { MAX_URGENT_SPLICES };
            for step in 0..limit {
                let queued = depth + dma.len() / slots;
                let action = if burst {
                    if queued >= recovery {
                        break;
                    }
                    Splice::Stretch(MatchPolicy::Any)
                } else if caught_up {
                    Splice::Squeeze(MatchPolicy::GoodOnly)
                } else {
                    splice_for(queued, host_rate, params)
                };
                match action {
                    Splice::Keep => break,
                    Splice::Stretch(policy) => {
                        if policy == MatchPolicy::GoodOnly && step >= MAX_NORMAL_SPLICES {
                            break;
                        }
                        match splicer.stretch(dma, policy) {
                            0 => break,
                            frames => added += frames * slots,
                        }
                    }
                    Splice::Squeeze(policy) => {
                        removed = splicer.squeeze(dma, policy) * slots;
                        break;
                    }
                }
            }
            if burst {
                self.recovery_frames = added / slots;
            } else if let Some(now) = arrival {
                self.cadence.previous = Some((now, depth + dma.len() / slots, frames));
                self.recovery_frames = self.recovery_frames.saturating_sub(removed / slots);
            }
        }
        // `stretch` already recorded the periods it put ahead of the DMA.
        splicer.remember(&dma[added..]);
        if added != 0 || removed != 0 {
            let duration =
                |n: usize| (n / slots) as u64 * 1_000_000_000 / u64::from(host_rate.get());
            self.inserted_ns += duration(added);
            self.removed_ns += duration(removed);
        }
        added as isize - removed as isize
    }
}

#[derive(Debug, Default)]
struct RateController {
    smoothed_error: Option<f64>,
    integral: f64,
}

impl RateController {
    /// Observe the ring around one DMA that adds `pushed` frames to `before`,
    /// and return the correction for the next one.
    fn observe(
        &mut self,
        before: usize,
        pushed: usize,
        rate: HostSampleRateHz,
        target_depth_secs: f64,
    ) -> RateCorrection {
        let seconds = |frames: f64| frames / f64::from(rate.get());
        let elapsed = seconds(pushed as f64);
        let error = target_depth_secs - seconds(before as f64 + pushed as f64 / 2.0);
        let smoothed = self.smoothed_error.get_or_insert(error);
        *smoothed += (error - *smoothed) * (1.0 - (-elapsed / SMOOTHING_SECS).exp());
        let error = *smoothed;

        self.integral = (self.integral + INTEGRAL * error * elapsed)
            .clamp(-MAX_CORRECTION, MAX_CORRECTION);
        RateCorrection::from_ratio(
            1.0 + (PROPORTIONAL * error + self.integral).clamp(-MAX_CORRECTION, MAX_CORRECTION),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44_100;
    const CALLBACK: usize = 512;
    const TONE_HZ: f64 = 440.0;

    struct Run {
        /// Every sample the device received after the first second.
        heard: Vec<f32>,
        shallowest: usize,
        deepest: usize,
        dropouts: usize,
        corrections: Vec<RateCorrection>,
    }

    /// Play a tone through the live producer path and callback: a 60 Hz game
    /// running at `speed(t)` of real time, whose DMAs alternate between late
    /// and on time by `jitter` seconds.
    fn simulate(seconds: f64, jitter: f64, speed: impl Fn(f64) -> f64) -> Run {
        const GUEST_FRAMES: usize = 480;
        let period = crate::AiSamplePeriod::new(48_681_812, 1690);
        let guest_rate = 48_681_812.0 / 1690.0;
        let dma_seconds = GUEST_FRAMES as f64 / guest_rate;
        let host_rate = HostSampleRateHz::new(RATE);
        let stereo = ChannelCount::STEREO;

        let (mut ring, consumer) = crate::realtime_output_transport(RATE as usize / 4 * 2);
        let mut consumer = consumer.with_declick(stereo, host_rate);
        let mut resampler = crate::BandlimitedResampler::new();
        let mut control = RingDepthControl::default();
        let (mut next_push, mut next_pull) = (0.0, 0.086);
        let mut run = Run {
            heard: Vec::new(),
            shallowest: usize::MAX,
            deepest: 0,
            dropouts: 0,
            corrections: Vec::new(),
        };
        let mut guest_frame = 0usize;
        let epoch = std::time::Instant::now();
        for index in 0.. {
            let push_at: f64 = next_push + if index % 2 == 1 { jitter } else { 0.0 };
            if push_at >= seconds {
                break;
            }
            while next_pull <= push_at {
                let mut data = [0.0; CALLBACK * 2];
                let outcome = consumer.drain_into_f32(&mut data);
                run.dropouts += usize::from(outcome.underrun_sample_slots != 0);
                if next_pull > 1.0 {
                    run.heard.extend(data.iter().step_by(2));
                    run.shallowest = run.shallowest.min(ring.len() / 2);
                    run.deepest = run.deepest.max(ring.len() / 2);
                }
                next_pull += CALLBACK as f64 / f64::from(RATE);
            }
            let input: Vec<i16> = (guest_frame..guest_frame + GUEST_FRAMES)
                .flat_map(|n| {
                    let turns = TONE_HZ * n as f64 / guest_rate;
                    [(20_000.0 * (std::f64::consts::TAU * turns).sin()).round() as i16; 2]
                })
                .collect();
            guest_frame += GUEST_FRAMES;
            let mut output = Vec::new();
            resampler.process_tagged(
                crate::GuestPcm16::new(&input, stereo),
                period,
                host_rate,
                control.correction(),
                Default::default(),
                &mut output,
            );
            let depth = (next_pull > 0.086).then(|| ring.len() / 2);
            control.steer(
                &mut output,
                depth,
                stereo,
                host_rate,
                Some(epoch + std::time::Duration::from_secs_f64(push_at)),
            );
            run.corrections.push(control.correction());
            let dropped = ring.push_dma(
                &output,
                crate::GuestDmaByteCount::new(GUEST_FRAMES as u32 * 4),
                Default::default(),
            );
            assert_eq!(dropped.dropped_sample_slots, 0, "ring overflow at {push_at}");
            next_push += dma_seconds / speed(next_push);
        }
        run
    }

    fn frames(ms: usize) -> usize {
        RATE as usize * ms / 1000
    }

    /// A steady tone's steepest step, with room for the pitch correction.
    fn assert_no_step(run: &Run, what: &str) {
        let steepest = std::f64::consts::TAU * TONE_HZ / f64::from(RATE) * 20_000.0 / 32_768.0;
        let worst = run
            .heard
            .windows(2)
            .map(|x| f64::from((x[1] - x[0]).abs()))
            .fold(0.0, f64::max);
        assert!(worst < steepest * 1.1, "{what}: step {worst}, tone {steepest}");
    }

    #[test]
    fn perf_splice_counts_the_actual_output_change() {
        let mut control = RingDepthControl::default();
        let mut dma = vec![1200; 2048];
        let rate = HostSampleRateHz::new(48_000);
        for depth in [None, Some(0), Some(0), Some(12_000)] {
            let (added, removed) = (control.inserted_ns, control.removed_ns);
            let before = dma.len();
            let correction = control.correction().parts();
            control.steer(&mut dma, depth, ChannelCount::STEREO, rate, None);
            assert_eq!(control.last_correction_ppm, Some(correction));
            let expected = |n: usize| (n / 2) as u64 * 1_000_000_000 / 48_000;
            assert_eq!(
                control.inserted_ns - added,
                expected(dma.len().saturating_sub(before))
            );
            assert_eq!(
                control.removed_ns - removed,
                expected(before.saturating_sub(dma.len()))
            );
        }
        assert!(control.inserted_ns > 0);
    }

    #[test]
    fn three_percent_clock_skew_neither_empties_nor_fills_the_ring() {
        for skew in [-0.03, -0.01, -0.002, 0.0, 0.002, 0.01, 0.03] {
            let run = simulate(90.0, 0.012, |_| 1.0 + skew);
            assert_eq!(run.dropouts, 0, "skew {skew}");
            assert!(run.shallowest > frames(20), "skew {skew}: {}", run.shallowest);
            assert!(run.deepest < frames(160), "skew {skew}: {}", run.deepest);
            assert_no_step(&run, &format!("skew {skew}"));
        }
    }

    #[test]
    fn slow_scenes_are_stretched_without_dropouts() {
        for speed in [0.9, 0.8, 0.65] {
            let slow = |t: f64| if (10.0..30.0).contains(&t) { speed } else { 1.0 };
            let run = simulate(50.0, 0.010, slow);
            assert_eq!(run.dropouts, 0, "speed {speed}");
            assert!(run.deepest < frames(160), "speed {speed}: {}", run.deepest);
            assert_no_step(&run, &format!("speed {speed}"));
        }
    }

    #[test]
    fn a_matched_clock_settles_on_the_nominal_rate() {
        let run = simulate(60.0, 0.0, |_| 1.0);
        let settled = &run.corrections[run.corrections.len() / 2..];
        for correction in settled {
            assert!(correction.parts().abs_diff(RateCorrection::PARTS) < 2_000, "{correction:?}");
        }
    }

    struct CadenceRun {
        heard: Vec<f32>,
        dropouts: usize,
        late_dropouts: usize,
        depth_samples_ms: Vec<f64>,
    }

    fn simulate_with_config(
        seconds: f64,
        period: crate::AiSamplePeriod,
        guest_frames_per_dma: usize,
        mut preset_at: impl FnMut(f64) -> AudioLatencyPreset,
        mut jitter_at: impl FnMut(usize, f64) -> f64,
    ) -> CadenceRun {
        let guest_rate = f64::from(period.video_clock_hz()) / f64::from(period.dacrate_plus_one());
        let dma_seconds = guest_frames_per_dma as f64 / guest_rate;
        let host_rate = HostSampleRateHz::new(RATE);
        let stereo = ChannelCount::STEREO;
        let initial_preset = preset_at(0.0);

        let (mut ring, consumer) = crate::realtime_output_transport(RATE as usize / 4 * 2);
        let mut consumer = consumer.with_declick_for_preset(stereo, host_rate, initial_preset);
        let mut resampler = crate::BandlimitedResampler::new();
        let mut control = RingDepthControl::default();
        control.set_preset(initial_preset);
        let start_drain = initial_preset.warmup_floor_ms() as f64 / 1000.0 + 0.006;
        let (mut next_push, mut next_pull) = (0.0, start_drain);
        let mut run = CadenceRun {
            heard: Vec::new(),
            dropouts: 0,
            late_dropouts: 0,
            depth_samples_ms: Vec::new(),
        };
        let mut guest_frame = 0usize;
        let epoch = std::time::Instant::now();
        for index in 0.. {
            let push_at = next_push + jitter_at(index, next_push);
            if push_at >= seconds {
                break;
            }
            let active_preset = preset_at(push_at);
            control.set_preset(active_preset);
            consumer.set_declick_reprime_slots(
                RATE as usize * active_preset.declick_reprime_ms() / 1000 * stereo.as_usize(),
            );
            while next_pull <= push_at {
                let mut data = [0.0; CALLBACK * 2];
                let outcome = consumer.drain_into_f32(&mut data);
                if outcome.underrun_sample_slots != 0 {
                    run.dropouts += 1;
                    if next_pull > seconds * 0.6 {
                        run.late_dropouts += 1;
                    }
                }
                if next_pull > 1.0 {
                    run.heard.extend(data.iter().step_by(2));
                    let depth_ms = (ring.len() / 2) as f64 * 1000.0 / f64::from(RATE);
                    run.depth_samples_ms.push(depth_ms);
                }
                next_pull += CALLBACK as f64 / f64::from(RATE);
            }
            let input: Vec<i16> = (guest_frame..guest_frame + guest_frames_per_dma)
                .flat_map(|n| {
                    let turns = TONE_HZ * n as f64 / guest_rate;
                    [(20_000.0 * (std::f64::consts::TAU * turns).sin()).round() as i16; 2]
                })
                .collect();
            guest_frame += guest_frames_per_dma;
            let mut output = Vec::new();
            resampler.process_tagged(
                crate::GuestPcm16::new(&input, stereo),
                period,
                host_rate,
                control.correction(),
                Default::default(),
                &mut output,
            );
            let depth = (next_pull > start_drain).then(|| ring.len() / 2);
            control.steer(
                &mut output,
                depth,
                stereo,
                host_rate,
                Some(epoch + std::time::Duration::from_secs_f64(push_at)),
            );
            let dropped = ring.push_dma(
                &output,
                crate::GuestDmaByteCount::new(guest_frames_per_dma as u32 * 4),
                Default::default(),
            );
            assert_eq!(dropped.dropped_sample_slots, 0, "ring overflow at {push_at}");
            next_push += dma_seconds;
        }
        run
    }

    fn mean_tail(samples: &[f64]) -> f64 {
        let tail = &samples[samples.len() / 2..];
        tail.iter().sum::<f64>() / tail.len().max(1) as f64
    }

    #[test]
    fn on_time_dmas_straddling_two_device_pulls_do_not_stretch() {
        for (preset, scale) in [(AudioLatencyPreset::Low, 1), (AudioLatencyPreset::Safe, 2)] {
            let mut control = RingDepthControl::default();
            control.set_preset(preset);
            let start = std::time::Instant::now();
            let rate = HostSampleRateHz::new(44_100);
            let mut depth = 1600 * scale;
            for i in 0..120 {
                let mut dma = vec![1200; 735 * scale * 2];
                let arrival = start + std::time::Duration::from_secs_f64((i * scale) as f64 / 60.0);
                let shift = control.steer(
                    &mut dma,
                    Some(depth),
                    ChannelCount::STEREO,
                    rate,
                    Some(arrival),
                );
                assert_eq!(shift, 0, "unexpected splice at DMA {i} under {preset:?}");
                let pulls = (i + 1) * 735 / 512 - i * 735 / 512;
                depth = depth + 735 * scale - pulls * 512 * scale;
            }
        }
    }

    #[test]
    fn low_latency_does_not_repeat_periods_for_small_arrival_jitter() {
        let mut control = RingDepthControl::default();
        control.set_preset(AudioLatencyPreset::Low);
        let start = std::time::Instant::now();
        let rate = HostSampleRateHz::new(44_100);
        let mut queued = 1600;
        let mut pulls = 0;
        for i in 0..120 {
            let delay_us = [0, 0, 0, 0, 1500, 0, 4000, 0][i % 8];
            let elapsed = std::time::Duration::from_secs_f64(i as f64 / 60.0)
                + std::time::Duration::from_micros(delay_us);
            let due = (elapsed.as_secs_f64() * 44_100.0) as usize / 512;
            queued -= (due - pulls) * 512;
            pulls = due;
            let mut dma = vec![1200; 735 * 2];
            let shift = control.steer(
                &mut dma,
                Some(queued),
                ChannelCount::STEREO,
                rate,
                Some(start + elapsed),
            );
            assert_eq!(shift, 0, "unexpected splice at DMA {i}");
            queued += 735;
        }
    }

    #[test]
    fn late_push_between_pulls_requires_a_steady_cadence() {
        let start = std::time::Instant::now();
        let rate = HostSampleRateHz::new(48_000);
        let mut control = RingDepthControl::default();
        let mut push = |ms, depth| {
            let mut dma = vec![1200; 1536 * 2];
            control.steer(
                &mut dma,
                Some(depth),
                ChannelCount::STEREO,
                rate,
                Some(start + std::time::Duration::from_millis(ms)),
            )
        };
        for ms in [0, 36, 68, 100, 132] {
            assert_eq!(push(ms, 3000), 0);
        }
        assert!(push(168, 3000) > 0);
        assert!(push(192, 4400) < 0);
    }

    #[test]
    fn a_long_gap_can_end_just_before_the_next_pull() {
        let rate = HostSampleRateHz::new(48_000);
        let mut control = RingDepthControl::default();
        let start = std::time::Instant::now();
        let mut push = |before: usize, ms| {
            let mut dma = vec![1200; 1600 * 2];
            control.steer(
                &mut dma,
                Some(before),
                ChannelCount::STEREO,
                rate,
                Some(start + std::time::Duration::from_millis(ms)),
            );
            before + dma.len() / 2
        };
        // Only four pulls fit before the late arrival. The next pull is
        // imminent and an additional 109 ms gap can span eleven pulls.
        let first = push(2770, 0);
        let next = push(first - 4 * 512, 52);
        assert!(next >= 11 * 512, "only {next} frames before the next gap");
    }

    #[test]
    fn a_stretched_dma_does_not_mask_a_second_late_push() {
        let rate = HostSampleRateHz::new(48_000);
        let mut control = RingDepthControl::default();
        let start = std::time::Instant::now();
        let mut push = |before: usize, ms| {
            let mut dma = vec![1200; 1600 * 2];
            control.steer(
                &mut dma,
                Some(before),
                ChannelCount::STEREO,
                rate,
                Some(start + std::time::Duration::from_millis(ms)),
            );
            before + dma.len() / 2
        };
        push(1650, 0);
        let first = push(1180, 33);
        assert!(first > 1180 + 1600);
        // Five 512-frame pulls consumed the previous DMA and its splice.
        // Pre-push depths alone understate the speed of this drain.
        let next = push(first - 5 * 512, 86);
        assert!(next >= 10 * 512, "only {next} frames before the next gap");
    }

    #[test]
    fn consecutive_late_dmas_recover_before_the_second_gap() {
        // A 33 ms DMA arrives 28 ms late. The next one takes another 104 ms,
        // then the producer catches up with the device clock.
        let run = simulate_with_config(
            60.0,
            crate::AiSamplePeriod::new(48_681_812, 1690),
            960,
            |_| AudioLatencyPreset::Safe,
            |i, _| match i {
                240 => 0.028,
                241 => 0.099,
                242 => 0.068,
                243 => 0.037,
                244 => 0.006,
                _ => 0.0,
            },
        );
        assert_eq!(run.dropouts, 0);
        let steady = simulate_with_config(
            60.0,
            crate::AiSamplePeriod::new(48_681_812, 1690),
            960,
            |_| AudioLatencyPreset::Safe,
            |_, _| 0.0,
        );
        let drift = mean_tail(&run.depth_samples_ms) - mean_tail(&steady.depth_samples_ms);
        assert!(drift.abs() < 2.0, "settled depth drifted by {drift} ms");
    }

    #[test]
    fn safe_and_low_presets_hold_distinct_host_queue_depths() {
        let ntsc = crate::AiSamplePeriod::new(48_681_812, 1690);
        let safe = simulate_with_config(
            25.0,
            ntsc,
            480,
            |_| AudioLatencyPreset::Safe,
            |i, _| if i % 2 == 1 { 0.004 } else { 0.0 },
        );
        let low = simulate_with_config(
            25.0,
            ntsc,
            480,
            |_| AudioLatencyPreset::Low,
            |i, _| if i % 2 == 1 { 0.004 } else { 0.0 },
        );
        assert_eq!(safe.dropouts, 0, "Safe preset should have zero dropouts");
        assert_eq!(low.dropouts, 0, "Low preset should have zero dropouts");
        let safe_ms = mean_tail(&safe.depth_samples_ms);
        let low_ms = mean_tail(&low.depth_samples_ms);
        assert!(
            (65.0..=95.0).contains(&safe_ms),
            "Safe preset should hold near 80 ms baseline, got {safe_ms:.1} ms"
        );
        assert!(
            (25.0..=55.0).contains(&low_ms),
            "Low preset should hold near 40 ms target, got {low_ms:.1} ms"
        );
        assert!(
            safe_ms - low_ms >= 25.0,
            "Low preset must materially lower queue depth vs Safe (safe={safe_ms:.1} ms, low={low_ms:.1} ms)"
        );
    }

    #[test]
    fn pal_and_ntsc_cadence_stay_dropout_free_in_safe_and_low_presets() {
        let cadences = [
            ("NTSC 60Hz", crate::AiSamplePeriod::new(48_681_812, 1690), 480),
            ("PAL 50Hz", crate::AiSamplePeriod::new(49_656_530, 1552), 640),
        ];
        for (name, period, frames_per_dma) in cadences {
            for preset in [AudioLatencyPreset::Safe, AudioLatencyPreset::Low] {
                let run = simulate_with_config(
                    20.0,
                    period,
                    frames_per_dma,
                    |_| preset,
                    |i, _| if i % 3 == 1 { 0.006 } else { 0.0 },
                );
                assert_eq!(
                    run.dropouts, 0,
                    "{name} in {preset:?} preset must remain dropout-free under normal jitter"
                );
                let steepest =
                    std::f64::consts::TAU * TONE_HZ / f64::from(RATE) * 20_000.0 / 32_768.0;
                let worst = run
                    .heard
                    .windows(2)
                    .map(|x| f64::from((x[1] - x[0]).abs()))
                    .fold(0.0, f64::max);
                assert!(
                    worst < steepest * 1.15,
                    "{name} {preset:?}: unexpected audio click step {worst} vs {steepest}"
                );
            }
        }
    }

    #[test]
    fn audio_underflow_and_recovery_under_heavy_jitter_in_low_preset() {
        let ntsc = crate::AiSamplePeriod::new(48_681_812, 1690);
        // Inject a 95 ms producer stall around t=8s that exceeds Low's 40 ms queue,
        // forcing real underflow callbacks, then resume normal cadence and verify clean recovery.
        let run = simulate_with_config(
            24.0,
            ntsc,
            480,
            |_| AudioLatencyPreset::Low,
            |i, t| {
                if (8.0..8.15).contains(&t) {
                    0.095
                } else if i % 2 == 1 {
                    0.005
                } else {
                    0.0
                }
            },
        );
        assert!(
            run.dropouts > 0,
            "95 ms stall must force an observable underrun in Low (40 ms) preset"
        );
        assert_eq!(
            run.late_dropouts, 0,
            "Low preset must recover cleanly after the stall with zero ongoing dropouts"
        );
        let recovered_ms = mean_tail(&run.depth_samples_ms);
        assert!(
            (25.0..=55.0).contains(&recovered_ms),
            "recovered Low preset depth should settle back near 40 ms, got {recovered_ms:.1} ms"
        );
        let steepest = std::f64::consts::TAU * TONE_HZ / f64::from(RATE) * 20_000.0 / 32_768.0;
        let worst = run
            .heard
            .windows(2)
            .map(|x| f64::from((x[1] - x[0]).abs()))
            .fold(0.0, f64::max);
        assert!(
            worst < steepest * 1.25,
            "declick fade must prevent a hard click across underflow/recovery: step {worst} vs {steepest}"
        );
    }

    #[test]
    fn live_preset_switch_converges_between_safe_and_low_without_dropouts() {
        let ntsc = crate::AiSamplePeriod::new(48_681_812, 1690);
        let run = simulate_with_config(
            36.0,
            ntsc,
            480,
            |t| {
                if (12.0..24.0).contains(&t) {
                    AudioLatencyPreset::Low
                } else {
                    AudioLatencyPreset::Safe
                }
            },
            |i, _| if i % 2 == 1 { 0.004 } else { 0.0 },
        );
        assert_eq!(run.dropouts, 0, "live Safe <-> Low switching must not underrun");
        let third = run.depth_samples_ms.len() / 3;
        let low_window = &run.depth_samples_ms[third + third / 2..2 * third];
        let back_safe_window = &run.depth_samples_ms[2 * third + third / 2..];
        let low_mean = low_window.iter().sum::<f64>() / low_window.len().max(1) as f64;
        let safe_mean = back_safe_window.iter().sum::<f64>() / back_safe_window.len().max(1) as f64;
        assert!(
            low_mean < 55.0 && safe_mean > 65.0 && safe_mean - low_mean >= 20.0,
            "live preset switch did not converge: low={low_mean:.1} ms, safe={safe_mean:.1} ms"
        );
    }

    #[test]
    fn safe_preset_absorbs_isolated_slow_gpu_frame_without_dropouts() {
        let ntsc = crate::AiSamplePeriod::new(48_681_812, 1690);
        // Inject an isolated 65 ms producer stall (e.g. a slow GPU present or
        // shader compilation hitch) into the Safe (~80 ms) preset and verify
        // zero dropouts plus clean depth recovery afterward.
        let run = simulate_with_config(
            24.0,
            ntsc,
            480,
            |_| AudioLatencyPreset::Safe,
            |i, t| {
                if (8.0..8.02).contains(&t) {
                    0.065
                } else if i % 2 == 1 {
                    0.004
                } else {
                    0.0
                }
            },
        );
        assert_eq!(
            run.dropouts, 0,
            "Safe preset must absorb an isolated 65 ms frame hitch without dropouts"
        );
        let recovered_ms = mean_tail(&run.depth_samples_ms);
        assert!(
            (65.0..=95.0).contains(&recovered_ms),
            "Safe preset should settle back near 80 ms after hitch recovery, got {recovered_ms:.1} ms"
        );
    }
}

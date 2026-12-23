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

use crate::time_splice::{MatchPolicy, TimeSplicer};
use crate::{ChannelCount, HostSampleRateHz};

/// Ring depth the controller holds, midway between DMA arrivals. Measured
/// arrival gaps of a full-speed game reach 54 ms.
const TARGET_DEPTH_SECS: f64 = 0.080;
/// Pitch stays within 17 cents. [`splice_for`] covers larger mismatches.
const MAX_CORRECTION: f64 = 0.01;
const SMOOTHING_SECS: f64 = 0.15;
/// `2w` and `w^2` for `w = 0.3 rad/s`.
const PROPORTIONAL: f64 = 0.6;
const INTEGRAL: f64 = 0.09;

/// A DMA must leave at least this much queued, or periods are repeated.
const STRETCH_BELOW_SECS: f64 = 0.065;
/// Below this the next long arrival gap is a dropout.
const URGENT_BELOW_SECS: f64 = 0.045;
/// A DMA that leaves more than this queued skips a period.
const SQUEEZE_ABOVE_SECS: f64 = 0.130;

/// What the splicer should do to the DMA about to be queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Splice {
    Keep,
    Stretch(MatchPolicy),
    Squeeze(MatchPolicy),
}

/// Judge the depth the ring will have once this DMA is queued.
fn splice_for(depth_after: usize, rate: HostSampleRateHz) -> Splice {
    let depth = depth_after as f64 / f64::from(rate.get());
    if depth < URGENT_BELOW_SECS {
        Splice::Stretch(MatchPolicy::Any)
    } else if depth < STRETCH_BELOW_SECS {
        Splice::Stretch(MatchPolicy::GoodOnly)
    } else if depth > SQUEEZE_ABOVE_SECS {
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

/// Producer-side owner of everything that keeps one host ring from running
/// empty or full.
#[derive(Debug, Default)]
pub(crate) struct RingDepthControl {
    rate: RateController,
    correction: RateCorrection,
    splicer: Option<TimeSplicer>,
    pub(crate) last_correction_ppm: Option<u32>,
    pub(crate) inserted_ns: u64,
    pub(crate) removed_ns: u64,
}

impl RingDepthControl {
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
    ) -> isize {
        const MAX_SPLICES: usize = 3;
        let slots = channels.as_usize();
        let splicer = self
            .splicer
            .get_or_insert_with(|| TimeSplicer::new(channels, host_rate));
        self.last_correction_ppm = Some(self.correction.parts());
        let mut added = 0;
        let mut removed = 0;
        if let Some(depth) = depth {
            self.correction = self.rate.observe(depth, dma.len() / slots, host_rate);
            for _ in 0..MAX_SPLICES {
                match splice_for(depth + dma.len() / slots, host_rate) {
                    Splice::Keep => break,
                    Splice::Stretch(policy) => match splicer.stretch(dma, policy) {
                        0 => break,
                        frames => added += frames * slots,
                    },
                    Splice::Squeeze(policy) => {
                        removed = splicer.squeeze(dma, policy) * slots;
                        break;
                    }
                }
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
    ) -> RateCorrection {
        let seconds = |frames: f64| frames / f64::from(rate.get());
        let elapsed = seconds(pushed as f64);
        let error = TARGET_DEPTH_SECS - seconds(before as f64 + pushed as f64 / 2.0);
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
            control.steer(&mut output, depth, stereo, host_rate);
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
            control.steer(&mut dma, depth, ChannelCount::STEREO, rate);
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
}

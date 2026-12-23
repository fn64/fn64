//! Pitch-preserving time stretch by whole signal periods.
//!
//! Rate control may bend pitch by about a percent. A game that misses its frame
//! rate by ten or twenty percent needs more audio than that yields, so the
//! remainder repeats (or, with a surplus, skips) one period of the signal at a
//! DMA boundary. The jump length is the lag at which the waveform best matches
//! itself, and both ends join on samples that were adjacent in the original or
//! through a crossfade, so no splice is a step. Untouched DMAs pass through
//! bit-exact.

use crate::{ChannelCount, HostSampleRateHz};

/// Lags cover one period down to 83 Hz, or several of anything higher.
const MIN_LAG_MS: usize = 4;
const MAX_LAG_MS: usize = 12;
/// Crossfade, and the span the match is judged on. Shorter than any lag.
const FADE_MS: usize = 3;
/// Normalized correlation below which a splice would be heard as a stutter.
const GOOD_MATCH: f64 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MatchPolicy {
    /// Wait for a DMA whose waveform repeats itself.
    GoodOnly,
    /// The ring is about to run dry: any splice beats a dropout.
    Any,
}

#[derive(Debug)]
pub(crate) struct TimeSplicer {
    channels: usize,
    fade: usize,
    min_lag: usize,
    max_lag: usize,
    /// The last `max_lag` frames handed to the ring.
    history: Vec<i16>,
}

impl TimeSplicer {
    pub(crate) fn new(channels: ChannelCount, rate: HostSampleRateHz) -> Self {
        let frames = |ms: usize| (rate.get() as usize * ms / 1000).max(1);
        Self {
            channels: channels.as_usize(),
            fade: frames(FADE_MS),
            min_lag: frames(MIN_LAG_MS),
            max_lag: frames(MAX_LAG_MS),
            history: Vec::new(),
        }
    }

    /// Repeat one period ahead of `chunk`. Returns the frames added.
    pub(crate) fn stretch(&mut self, chunk: &mut Vec<i16>, policy: MatchPolicy) -> usize {
        let have = self.history.len() / self.channels;
        if chunk.len() / self.channels < self.fade || have < self.min_lag {
            return 0;
        }
        let lags = self.min_lag..=self.max_lag.min(have);
        let candidate = |lag: usize| &self.history[(have - lag) * self.channels..];
        let Some(lag) = self.best_lag(chunk, lags, candidate, policy) else {
            return 0;
        };
        let mut period = candidate(lag).to_vec();
        self.crossfade_into(chunk, &mut period);
        self.remember(&period);
        chunk.splice(..0, period);
        lag
    }

    /// Skip one period at the start of `chunk`. Returns the frames removed.
    pub(crate) fn squeeze(&mut self, chunk: &mut Vec<i16>, policy: MatchPolicy) -> usize {
        let frames = chunk.len() / self.channels;
        if frames < self.min_lag + self.fade {
            return 0;
        }
        let lags = self.min_lag..=self.max_lag.min(frames - self.fade);
        let candidate = |lag: usize| &chunk[lag * self.channels..];
        let Some(lag) = self.best_lag(chunk, lags, candidate, policy) else {
            return 0;
        };
        let mut rest = candidate(lag).to_vec();
        self.crossfade_into(chunk, &mut rest);
        *chunk = rest;
        lag
    }

    /// Record frames that reach the ring, for a later [`Self::stretch`].
    pub(crate) fn remember(&mut self, played: &[i16]) {
        self.history.extend_from_slice(played);
        let excess = self
            .history
            .len()
            .saturating_sub(self.max_lag * self.channels);
        self.history.drain(..excess);
    }

    /// Start `to` as the continuation `from` and end the fade on `to` itself.
    fn crossfade_into(&self, from: &[i16], to: &mut [i16]) {
        let frames = to
            .chunks_exact_mut(self.channels)
            .zip(from.chunks_exact(self.channels))
            .take(self.fade);
        for (index, (to, from)) in frames.enumerate() {
            let weight = (index + 1) as f32 / (self.fade + 1) as f32;
            for (to, from) in to.iter_mut().zip(from) {
                *to = (f32::from(*from) * (1.0 - weight) + f32::from(*to) * weight).round() as i16;
            }
        }
    }

    fn best_lag<'a>(
        &self,
        reference: &[i16],
        lags: std::ops::RangeInclusive<usize>,
        candidate: impl Fn(usize) -> &'a [i16],
        policy: MatchPolicy,
    ) -> Option<usize> {
        let mono = |samples: &[i16]| -> Vec<f32> {
            samples
                .chunks_exact(self.channels)
                .take(self.fade)
                .map(|frame| frame.iter().map(|&sample| f32::from(sample)).sum())
                .collect()
        };
        let energy = |samples: &[f32]| samples.iter().map(|x| f64::from(x * x)).sum::<f64>();
        let reference = mono(reference);
        let reference_energy = energy(&reference);
        let mut best = None;
        // Longest first, and a shorter lag must match better: when both are equal, a long
        // jump covers a deficit with fewer splices.
        for lag in lags.rev() {
            let other = mono(candidate(lag));
            let product: f64 = reference
                .iter()
                .zip(&other)
                .map(|(a, b)| f64::from(a * b))
                .sum();
            // One LSB of power per frame makes silence match silence.
            let floor = self.fade as f64;
            let score = (product + floor)
                / ((reference_energy + floor) * (energy(&other) + floor)).sqrt();
            if best.is_none_or(|(_, top)| score > top + 0.001) {
                best = Some((lag, score));
            }
        }
        best.filter(|&(_, score)| policy == MatchPolicy::Any || score >= GOOD_MATCH)
            .map(|(lag, _)| lag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44_100;

    fn sine(frames: std::ops::Range<usize>, hz: f64) -> Vec<i16> {
        frames
            .flat_map(|n| {
                let x = 20_000.0 * (std::f64::consts::TAU * hz * n as f64 / f64::from(RATE)).sin();
                [x.round() as i16; 2]
            })
            .collect()
    }

    fn splicer() -> TimeSplicer {
        TimeSplicer::new(ChannelCount::STEREO, HostSampleRateHz::new(RATE))
    }

    fn worst_step(samples: &[i16]) -> i32 {
        samples
            .windows(3)
            .step_by(2)
            .map(|x| (i32::from(x[2]) - i32::from(x[0])).abs())
            .max()
            .unwrap()
    }

    #[test]
    fn stretching_and_squeezing_a_tone_never_steps() {
        for hz in [110.0, 440.0, 1_730.0] {
            let natural = worst_step(&sine(0..RATE as usize, hz));
            for stretch in [true, false] {
                let mut splicer = splicer();
                let (mut out, mut changed) = (Vec::new(), 0);
                for index in 0..60 {
                    let mut chunk = sine(index * 735..(index + 1) * 735, hz);
                    changed += if stretch {
                        splicer.stretch(&mut chunk, MatchPolicy::GoodOnly)
                    } else {
                        splicer.squeeze(&mut chunk, MatchPolicy::GoodOnly)
                    };
                    splicer.remember(&chunk);
                    out.extend(chunk);
                }
                let frames = out.len() / 2;
                let expected = if stretch { 60 * 735 + changed } else { 60 * 735 - changed };
                assert_eq!(frames, expected);
                assert!(changed > 60 * 735 / 5, "{hz} Hz changed {changed} frames");
                let worst = worst_step(&out);
                assert!(worst <= natural + natural / 20 + 2, "{hz} Hz: {worst} > {natural}");
            }
        }
    }

    #[test]
    fn a_poor_match_is_spliced_only_when_the_ring_is_nearly_dry() {
        let mut state = 1u32;
        let mut noise = |frames: usize| -> Vec<i16> {
            (0..frames)
                .flat_map(|_| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    [(state >> 18) as i16 - 8_192; 2]
                })
                .collect()
        };
        let mut splicer = splicer();
        splicer.remember(&noise(735));
        let original = noise(735);
        let mut chunk = original.clone();
        assert_eq!(splicer.stretch(&mut chunk, MatchPolicy::GoodOnly), 0);
        assert_eq!(chunk, original);
        assert_ne!(splicer.stretch(&mut chunk, MatchPolicy::Any), 0);
    }

    #[test]
    fn nothing_is_spliced_without_enough_audio() {
        let mut splicer = splicer();
        let mut chunk = sine(0..735, 440.0);
        assert_eq!(splicer.stretch(&mut chunk, MatchPolicy::Any), 0, "no history");
        let mut short = sine(0..100, 440.0);
        splicer.remember(&chunk);
        assert_eq!(splicer.stretch(&mut short, MatchPolicy::Any), 0);
        assert_eq!(splicer.squeeze(&mut short, MatchPolicy::Any), 0);
    }
}

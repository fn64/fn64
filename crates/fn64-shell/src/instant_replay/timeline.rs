//! Host timestamps only. A click closes a half-open interval of whole video ticks.
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use super::{Stereo, RGB};

pub(super) const FPS: usize = 15;
pub(super) const RATE: usize = 48_000;
const SECONDS: usize = 15;
const FRAMES: usize = FPS * SECONDS;
const SAMPLES: usize = RATE * SECONDS;
const PER_TICK: usize = RATE / FPS;
// The current tick is incomplete. PCM can also run ahead by one callback
// and continue while a submitted readback completes (up to 100 ms).
const VIDEO_CAPACITY: usize = FRAMES + 1;
const PCM_CAPACITY: usize = SAMPLES + RATE / 5;

pub(super) fn ticks(duration: Duration, rate: usize) -> usize {
    (duration.as_nanos() * rate as u128 / 1_000_000_000) as usize
}

pub(super) struct Clip {
    pub video: Vec<Arc<[u8]>>,
    pub audio: Vec<Stereo>,
    pub has_audio: bool,
}

pub(super) struct Ring {
    epoch: Instant,
    frames: VecDeque<(usize, Arc<[u8]>)>,
    audio: Box<[Stereo]>,
    cursor: usize,
    phase: usize,
    source_rate: usize,
}

impl Ring {
    pub fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            frames: VecDeque::with_capacity(VIDEO_CAPACITY),
            audio: vec![[0; 2]; PCM_CAPACITY].into_boxed_slice(),
            cursor: 0,
            phase: 0,
            source_rate: 0,
        }
    }

    pub fn picture(&mut self, at: Instant, rgb: Arc<[u8]>) {
        debug_assert_eq!(rgb.len(), RGB);
        let tick = ticks(at.duration_since(self.epoch), FPS);
        if self.frames.back().is_some_and(|(last, _)| *last >= tick) {
            return;
        }
        // Keep a predecessor to cover a missed tick at the left edge.
        let start = tick.saturating_sub(FRAMES);
        while self.frames.get(1).is_some_and(|(next, _)| *next <= start) {
            self.frames.pop_front();
        }
        self.frames.push_back((tick, rgb));
    }

    pub fn samples(&mut self, at: Instant, rate: usize, pcm: &[Stereo]) {
        let start = ticks(at.duration_since(self.epoch), RATE);
        let span = pcm.len() * RATE;
        let discontinuity = start.abs_diff(self.cursor) > RATE / 250;
        if start + span.div_ceil(rate) <= self.cursor {
            return;
        }
        if discontinuity || self.source_rate != rate {
            self.source_rate = rate;
            self.phase = self.cursor.saturating_sub(start) * rate;
            for i in self.cursor.max(start.saturating_sub(PCM_CAPACITY))..start {
                self.audio[i % PCM_CAPACITY] = [0; 2];
            }
            self.cursor = self.cursor.max(start);
        }
        // Carry the fractional source position across callback boundaries.
        while self.phase < span {
            self.audio[self.cursor % PCM_CAPACITY] = pcm[self.phase / RATE];
            self.cursor += 1;
            self.phase += rate;
        }
        self.phase -= span;
    }

    pub fn clip(&self, at: Instant) -> Result<Clip, String> {
        let end = ticks(at.duration_since(self.epoch), FPS);
        let start = end.saturating_sub(FRAMES);
        let mut pictures = self
            .frames
            .iter()
            .take_while(|(tick, _)| *tick < end)
            .peekable();
        let Some((earliest, initial)) = pictures.next() else {
            return Err("No recent replay frames yet".into());
        };
        if *earliest < start && !pictures.clone().any(|(tick, _)| *tick >= start) {
            return Err("No recent replay frames yet".into());
        }
        let mut frame = initial;
        let first = start.max(*earliest);
        let mut video = Vec::with_capacity(end - first);
        for tick in first..end {
            while let Some((_, next)) = pictures.next_if(|(time, _)| *time <= tick) {
                frame = next;
            }
            video.push(Arc::clone(frame));
        }
        let audio = (first * PER_TICK..end * PER_TICK)
            .map(|i| {
                if i < self.cursor && self.cursor - i <= PCM_CAPACITY {
                    self.audio[i % PCM_CAPACITY]
                } else {
                    [0; 2]
                }
            })
            .collect();
        Ok(Clip {
            video,
            audio,
            has_audio: self.cursor > first * PER_TICK,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::CHUNK;
    use super::*;

    #[test]
    fn click_excludes_incomplete_tick_and_keeps_last_fifteen_seconds() {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        for i in 0..=16 {
            let at = epoch + Duration::from_secs(i);
            ring.picture(at, vec![i as u8; RGB].into());
            let count = if i == 16 { CHUNK } else { RATE };
            ring.samples(at, RATE, &vec![[i as i16, 0]; count]);
        }
        let clip = ring.clip(epoch + Duration::from_secs(16)).unwrap();
        assert_eq!(clip.video.len(), 15 * FPS);
        assert_eq!(clip.video[0][0], 1);
        assert_eq!(clip.video.last().unwrap()[0], 15);
        assert_eq!(clip.audio.len(), 15 * RATE);
        assert_eq!(clip.audio.first().unwrap()[0], 1);
        assert_eq!(clip.audio.last().unwrap()[0], 15);
    }

    #[test]
    fn bounded_payload_even_with_pinned_export_and_wraparound() {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        let at = |tick: usize| {
            epoch + Duration::from_nanos((tick as u64 * 1_000_000_000).div_ceil(FPS as u64))
        };
        let mut pinned = None;
        for i in 0..=3 * FRAMES {
            let rgb: Arc<[u8]> = vec![i as u8; RGB].into();
            ring.picture(at(i), rgb.clone());
            ring.picture(at(i), rgb);
            ring.samples(at(i), RATE, &[[i as i16, 7]; PER_TICK]);
            assert!(ring.frames.len() <= VIDEO_CAPACITY);
            if i == FRAMES {
                pinned = Some(ring.clip(at(i)).unwrap());
            }
        }
        let pinned = pinned.unwrap();
        assert_eq!(pinned.video[0][0], 0);
        assert_eq!(pinned.audio[0], [0, 7]);
        let latest = ring.clip(at(3 * FRAMES)).unwrap();
        assert_eq!(latest.video.len(), 225);
        assert_eq!(latest.audio.len(), 720_000);
        for i in 0..FRAMES {
            assert_eq!(latest.video[i][0], (2 * FRAMES + i) as u8);
            assert_eq!(latest.audio[i * PER_TICK], [(2 * FRAMES + i) as i16, 7]);
        }
        let live = ring.frames.len() * RGB + size_of_val(&*ring.audio);
        let snapshot = pinned.video.len() * RGB + pinned.audio.len() * size_of::<Stereo>();
        assert_eq!(live, 54_988_800);
        assert_eq!(live + snapshot, 109_708_800);
        let staging = super::super::QUEUE * size_of::<super::super::Event>()
            + 2 * RGB
            + (super::super::WIDTH * super::super::HEIGHT * 8) as usize;
        assert!(live + snapshot + staging < 106 * 1024 * 1024);
    }

    #[test]
    fn early_save_holds_gaps_ignores_stale_and_out_of_order_frames() {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        let at = |s| epoch + Duration::from_secs(s);
        ring.picture(at(1), vec![1; RGB].into());
        assert!(ring.clip(at(1)).is_err());
        let early = ring.clip(at(2)).unwrap();
        assert_eq!(early.video.len(), FPS);
        assert_eq!(early.audio.len(), RATE);
        assert!(!early.has_audio);
        ring.picture(at(4), vec![4; RGB].into());
        ring.picture(at(3), vec![3; RGB].into());
        let clip = ring.clip(at(17)).unwrap();
        assert_eq!(clip.video.len(), FRAMES);
        assert_eq!(clip.video[2 * FPS - 1][0], 1);
        assert_eq!(clip.video[2 * FPS][0], 4);
        assert!(ring.clip(at(20)).is_err());
    }

    #[test]
    fn timestamp_jitter_does_not_rewind_audio_and_gaps_are_silent() {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        let at = |ms| epoch + Duration::from_millis(ms);
        ring.samples(epoch, RATE, &[[1, 2]; 960]);
        ring.samples(epoch, RATE, &[[3, 4]; 480]);
        assert_eq!(ring.cursor, 960);
        ring.samples(at(10), RATE, &[[5, 6]; 960]);
        assert_eq!(ring.cursor, 1440);
        assert_eq!(ring.audio[959], [1, 2]);
        assert_eq!(ring.audio[960], [5, 6]);
        ring.samples(at(40), 44_100, &[[7, 8]; 441]);
        assert_eq!(ring.cursor, 2400);
        assert_eq!(ring.audio[1919], [0, 0]);
        assert_eq!(ring.audio[1920], [7, 8]);
    }

    #[test]
    fn fractional_resampling_matches_continuous_44100_hz_input() {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        let input: Vec<_> = (0..441_000).map(|i| [i as i16, 0]).collect();
        for (i, chunk) in input.chunks(CHUNK).enumerate() {
            let at = epoch + Duration::from_secs_f64((i * CHUNK) as f64 / 44_100.0);
            ring.samples(at, 44_100, chunk);
            let consumed = ((i + 1) * CHUNK).min(input.len());
            assert_eq!(ring.cursor, (consumed * RATE).div_ceil(44_100));
        }
        assert_eq!(ring.cursor, 480_000);
        for (i, sample) in ring.audio[..ring.cursor].iter().enumerate() {
            assert_eq!(*sample, input[i * 44_100 / RATE]);
        }
    }
}

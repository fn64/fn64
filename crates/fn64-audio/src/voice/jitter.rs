//! Per-peer jitter buffer with sequence reordering, bounded burst drop-oldest,
//! and clean fade-to-silence packet-loss concealment.

use std::collections::BTreeMap;

use super::codec::VOICE_FRAME_SAMPLES;
use super::vad::{pcm_rms, smooth_level};

/// Target priming depth before starting playout of a new talkspurt (2 × 20 ms = 40 ms).
pub const JITTER_TARGET_FRAMES: usize = 2;
/// Hard upper bound on queued frames per peer (6 × 20 ms = 120 ms).
/// Bursts beyond this cap drop the oldest frames so latency stays bounded.
pub const JITTER_MAX_FRAMES: usize = 6;
/// Frames without incoming voice before clearing the peer's speaking indicator (~240 ms).
const SPEAKING_HOLD_FRAMES: u16 = 12;
/// Forward sequence jump large enough to treat as a fresh talkspurt / clock resync.
const RESYNC_SEQ_JUMP: i16 = 32;

#[derive(Clone, Debug)]
struct QueuedFrame {
    samples: [i16; VOICE_FRAME_SAMPLES],
    rms: f32,
}

/// Ordered per-peer jitter buffer consuming 20 ms decoded mono PCM frames.
#[derive(Clone, Debug)]
pub struct PeerJitterBuffer {
    /// Buffered frames keyed by monotonic unwrapped sequence number so
    /// `u16` wrap-around never misorders packets.
    frames: BTreeMap<u64, QueuedFrame>,
    /// Next unwrapped sequence expected for playout.
    playout_seq: Option<u64>,
    /// Highest unwrapped sequence observed (used to unwrap incoming `u16`s).
    anchor_seq: Option<u64>,
    /// Waiting for `JITTER_TARGET_FRAMES` before beginning playout of a talkspurt.
    priming: bool,
    /// Last output sample for click-free fade-to-silence concealment.
    last_sample: f32,
    /// Remaining frames to keep `speaking == true` after the last played voice frame.
    speaking_hold: u16,
    smoothed_level: f32,
    dropped_overflow: u64,
    dropped_late_or_dup: u64,
    concealed_frames: u64,
}

impl Default for PeerJitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerJitterBuffer {
    pub fn new() -> Self {
        Self {
            frames: BTreeMap::new(),
            playout_seq: None,
            anchor_seq: None,
            priming: true,
            last_sample: 0.0,
            speaking_hold: 0,
            smoothed_level: 0.0,
            dropped_overflow: 0,
            dropped_late_or_dup: 0,
            concealed_frames: 0,
        }
    }

    pub fn buffered_frames(&self) -> usize {
        self.frames.len()
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking_hold > 0
    }

    pub fn level(&self) -> f32 {
        if self.is_speaking() {
            self.smoothed_level
        } else {
            0.0
        }
    }

    pub fn dropped_overflow(&self) -> u64 {
        self.dropped_overflow
    }

    pub fn dropped_late_or_dup(&self) -> u64 {
        self.dropped_late_or_dup
    }

    pub fn concealed_frames(&self) -> u64 {
        self.concealed_frames
    }

    /// Clear buffered frames and speaking state (e.g. peer disconnected or muted).
    pub fn reset(&mut self) {
        self.frames.clear();
        self.playout_seq = None;
        self.anchor_seq = None;
        self.priming = true;
        self.speaking_hold = 0;
        self.smoothed_level = 0.0;
    }

    /// Mark an explicit end-of-talkspurt from the remote peer.
    pub fn mark_end_of_talkspurt(&mut self) {
        self.speaking_hold = 0;
        self.smoothed_level = 0.0;
        if self.frames.is_empty() {
            self.playout_seq = None;
            self.priming = true;
        }
    }

    /// Push one decoded 20 ms frame with its wire `u16` sequence number.
    ///
    /// Returns `true` if accepted into the buffer, `false` if rejected as
    /// duplicate or stale (already passed playout cursor).
    pub fn push(&mut self, seq: u16, samples: [i16; VOICE_FRAME_SAMPLES]) -> bool {
        let rms = pcm_rms(&samples);
        let unwrapped = match self.anchor_seq {
            None => {
                let u = u64::from(seq);
                self.anchor_seq = Some(u);
                self.playout_seq = Some(u);
                self.priming = true;
                u
            }
            Some(anchor) => {
                let delta = seq.wrapping_sub(anchor as u16) as i16;
                if delta > RESYNC_SEQ_JUMP && self.frames.is_empty() {
                    // Fresh talkspurt after silence: re-anchor cleanly.
                    let u = anchor.saturating_add(delta as u64);
                    self.anchor_seq = Some(u);
                    self.playout_seq = Some(u);
                    self.priming = true;
                    u
                } else if delta >= 0 {
                    let u = anchor.saturating_add(delta as u64);
                    self.anchor_seq = Some(u);
                    u
                } else {
                    let back = delta.unsigned_abs() as u64;
                    let Some(u) = anchor.checked_sub(back) else {
                        self.dropped_late_or_dup += 1;
                        return false;
                    };
                    u
                }
            }
        };

        let playout = self.playout_seq.unwrap_or(unwrapped);
        if unwrapped < playout || self.frames.contains_key(&unwrapped) {
            self.dropped_late_or_dup += 1;
            return false;
        }

        self.frames.insert(unwrapped, QueuedFrame { samples, rms });
        self.speaking_hold = SPEAKING_HOLD_FRAMES;
        self.smoothed_level = smooth_level(self.smoothed_level, rms);

        // Enforce bounded burst depth by dropping oldest queued packets.
        while self.frames.len() > JITTER_MAX_FRAMES {
            if let Some((&oldest_seq, _)) = self.frames.iter().next() {
                self.frames.remove(&oldest_seq);
                self.dropped_overflow += 1;
            }
        }
        // Keep playout cursor at or ahead of the oldest surviving frame.
        if let Some(&oldest_seq) = self.frames.keys().next() {
            if self.playout_seq.is_none_or(|p| p < oldest_seq) {
                self.playout_seq = Some(oldest_seq);
            }
        }
        true
    }

    /// Pull one 20 ms normalized `f32` frame (`-1.0..=1.0`) for mixing.
    ///
    /// - Holds silence while priming until [`JITTER_TARGET_FRAMES`] packets arrive.
    /// - Plays queued frames in strict sequence order.
    /// - On missing frame, performs a smooth linear fade-to-silence from
    ///   `last_sample` so packet loss or disconnect never clicks.
    pub fn pull_frame(&mut self, out: &mut [f32; VOICE_FRAME_SAMPLES]) {
        if self.priming {
            if self.frames.len() < JITTER_TARGET_FRAMES {
                self.fade_to_silence(out);
                self.decay_speaking();
                return;
            }
            self.priming = false;
        }

        let Some(expected) = self.playout_seq else {
            self.fade_to_silence(out);
            self.decay_speaking();
            return;
        };

        if let Some(frame) = self.frames.remove(&expected) {
            self.playout_seq = Some(expected + 1);
            for (dst, &src) in out.iter_mut().zip(frame.samples.iter()) {
                *dst = f32::from(src) / f32::from(i16::MAX);
            }
            self.last_sample = out[VOICE_FRAME_SAMPLES - 1];
            self.speaking_hold = SPEAKING_HOLD_FRAMES;
            self.smoothed_level = smooth_level(self.smoothed_level, frame.rms);
            return;
        }

        // Frame missing: if later frames are already queued, advance past the
        // lost sequence and conceal this slot; otherwise return to priming.
        if !self.frames.is_empty() {
            self.playout_seq = Some(expected + 1);
            self.concealed_frames += 1;
        } else {
            self.priming = true;
            self.playout_seq = None;
        }
        self.fade_to_silence(out);
        self.decay_speaking();
    }

    fn fade_to_silence(&mut self, out: &mut [f32; VOICE_FRAME_SAMPLES]) {
        if self.last_sample.abs() < 1e-5 {
            out.fill(0.0);
            self.last_sample = 0.0;
            return;
        }
        let start = self.last_sample;
        let denom = VOICE_FRAME_SAMPLES as f32;
        for (i, dst) in out.iter_mut().enumerate() {
            let gain = 1.0 - ((i + 1) as f32 / denom);
            *dst = start * gain;
        }
        self.last_sample = 0.0;
    }

    fn decay_speaking(&mut self) {
        if self.speaking_hold > 0 {
            self.speaking_hold -= 1;
        }
        if self.speaking_hold == 0 {
            self.smoothed_level = 0.0;
        } else {
            self.smoothed_level *= 0.85;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tagged_frame(tag: i16) -> [i16; VOICE_FRAME_SAMPLES] {
        [tag; VOICE_FRAME_SAMPLES]
    }

    #[test]
    fn reorders_out_of_order_packets_and_rejects_duplicates() {
        let mut jb = PeerJitterBuffer::new();
        assert!(jb.push(10, tagged_frame(1000)));
        // Duplicate rejected.
        assert!(!jb.push(10, tagged_frame(1000)));
        assert_eq!(jb.dropped_late_or_dup(), 1);
        // Out-of-order: 12 before 11.
        assert!(jb.push(12, tagged_frame(3000)));
        assert!(jb.push(11, tagged_frame(2000)));

        let mut out = [0.0f32; VOICE_FRAME_SAMPLES];
        jb.pull_frame(&mut out);
        assert!((out[0] - 1000.0 / 32767.0).abs() < 1e-4);
        jb.pull_frame(&mut out);
        assert!((out[0] - 2000.0 / 32767.0).abs() < 1e-4);
        jb.pull_frame(&mut out);
        assert!((out[0] - 3000.0 / 32767.0).abs() < 1e-4);

        // Late packet behind playout cursor rejected.
        assert!(!jb.push(10, tagged_frame(9999)));
        assert_eq!(jb.dropped_late_or_dup(), 2);
    }

    #[test]
    fn burst_exceeding_cap_drops_oldest_and_keeps_latest() {
        let mut jb = PeerJitterBuffer::new();
        for seq in 0u16..12 {
            assert!(jb.push(seq, tagged_frame((seq as i16 + 1) * 1000)));
        }
        assert_eq!(jb.buffered_frames(), JITTER_MAX_FRAMES);
        assert_eq!(jb.dropped_overflow(), (12 - JITTER_MAX_FRAMES) as u64);

        let mut out = [0.0f32; VOICE_FRAME_SAMPLES];
        jb.pull_frame(&mut out);
        let expected_tag = (12 - JITTER_MAX_FRAMES + 1) as f32 * 1000.0 / 32767.0;
        assert!((out[0] - expected_tag).abs() < 1e-4);
    }

    #[test]
    fn missing_packet_fades_smoothly_to_silence_and_reset_silences_immediately() {
        let mut jb = PeerJitterBuffer::new();
        assert!(jb.push(0, tagged_frame(16_000)));
        assert!(jb.push(2, tagged_frame(16_000)));
        assert!(jb.push(3, tagged_frame(16_000)));

        let mut out = [0.0f32; VOICE_FRAME_SAMPLES];
        jb.pull_frame(&mut out); // seq 0
        assert!(out[0] > 0.45);

        // seq 1 is missing -> linear fade to 0.0.
        jb.pull_frame(&mut out);
        assert_eq!(jb.concealed_frames(), 1);
        assert!(out[0] > out[VOICE_FRAME_SAMPLES / 2]);
        assert!(out[VOICE_FRAME_SAMPLES - 1].abs() < 1e-5);

        // seq 2 resumes cleanly.
        jb.pull_frame(&mut out);
        assert!(out[0] > 0.45);

        // Peer disconnect / reset silences immediately and clears speaking.
        jb.reset();
        assert!(!jb.is_speaking());
        assert_eq!(jb.level(), 0.0);
        jb.pull_frame(&mut out);
        assert!(out.iter().all(|&s| s.abs() < 0.5));
        jb.pull_frame(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn sequence_numbers_wrap_cleanly_across_u16_max() {
        let mut jb = PeerJitterBuffer::new();
        assert!(jb.push(u16::MAX - 1, tagged_frame(4000)));
        assert!(jb.push(u16::MAX, tagged_frame(8000)));
        assert!(jb.push(0, tagged_frame(12000)));

        let mut out = [0.0f32; VOICE_FRAME_SAMPLES];
        for expected in [4000.0, 8000.0, 12000.0] {
            jb.pull_frame(&mut out);
            assert!((out[0] - expected / 32767.0).abs() < 1e-4);
        }
    }
}

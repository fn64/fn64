//! Multi-peer voice mixer (per-peer mute, `0.0..=2.0` volume, deafen silence,
//! soft clipping) and linear sample-rate resampler between 16 kHz mono voice
//! and host `cpal` stream rates.

use std::collections::BTreeMap;

use super::codec::{VOICE_FRAME_SAMPLES, VOICE_SAMPLE_RATE_HZ};
use super::jitter::PeerJitterBuffer;

/// Maximum per-peer volume multiplier (`200%`).
pub const MAX_PEER_VOLUME: f32 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeerVoiceStatus {
    pub speaking: bool,
    pub level: f32,
    pub muted: bool,
    pub volume: f32,
}

#[derive(Clone, Debug)]
struct PeerTrack {
    jitter: PeerJitterBuffer,
    muted: bool,
    volume: f32,
}

impl Default for PeerTrack {
    fn default() -> Self {
        Self {
            jitter: PeerJitterBuffer::new(),
            muted: false,
            volume: 1.0,
        }
    }
}

/// Mixes decoded 16 kHz mono frames from all remote room peers.
#[derive(Clone, Debug, Default)]
pub struct VoiceMixer {
    peers: BTreeMap<u8, PeerTrack>,
    deafened: bool,
}

impl VoiceMixer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
    }

    pub fn is_deafened(&self) -> bool {
        self.deafened
    }

    pub fn set_peer_muted(&mut self, peer_id: u8, muted: bool) {
        let track = self.peers.entry(peer_id).or_default();
        track.muted = muted;
        if muted {
            track.jitter.reset();
        }
    }

    pub fn set_peer_volume(&mut self, peer_id: u8, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, MAX_PEER_VOLUME)
        } else {
            1.0
        };
        self.peers.entry(peer_id).or_default().volume = clamped;
    }

    pub fn reset_peer_jitter(&mut self, peer_id: u8) {
        if let Some(track) = self.peers.get_mut(&peer_id) {
            track.jitter.reset();
        }
    }

    pub fn peer_left(&mut self, peer_id: u8) {
        self.peers.remove(&peer_id);
    }

    /// Push one decoded 20 ms frame from `peer_id`.
    ///
    /// Ignored when the peer is locally muted or when the user is deafened so
    /// no stale audio accumulates.
    pub fn push_decoded(&mut self, peer_id: u8, seq: u16, samples: [i16; VOICE_FRAME_SAMPLES]) {
        let track = self.peers.entry(peer_id).or_default();
        if self.deafened || track.muted {
            track.jitter.reset();
            return;
        }
        track.jitter.push(seq, samples);
    }

    pub fn mark_end_of_talkspurt(&mut self, peer_id: u8) {
        if let Some(track) = self.peers.get_mut(&peer_id) {
            track.jitter.mark_end_of_talkspurt();
        }
    }

    /// Pull one 20 ms mixed 16 kHz mono frame (`-1.0..=1.0`).
    pub fn mix_frame(&mut self) -> [f32; VOICE_FRAME_SAMPLES] {
        let mut mix = [0.0f32; VOICE_FRAME_SAMPLES];
        let mut scratch = [0.0f32; VOICE_FRAME_SAMPLES];

        for track in self.peers.values_mut() {
            track.jitter.pull_frame(&mut scratch);
            if self.deafened || track.muted || track.volume <= 0.0 {
                continue;
            }
            let gain = track.volume;
            for (dst, &src) in mix.iter_mut().zip(scratch.iter()) {
                *dst += src * gain;
            }
        }

        if self.deafened {
            mix.fill(0.0);
            return mix;
        }

        // Smooth soft-clipping when multiple loud peers overlap.
        for sample in &mut mix {
            *sample = soft_clip(*sample);
        }
        mix
    }

    pub fn peer_status(&self, peer_id: u8) -> PeerVoiceStatus {
        match self.peers.get(&peer_id) {
            Some(track) => PeerVoiceStatus {
                speaking: !self.deafened && !track.muted && track.jitter.is_speaking(),
                level: if self.deafened || track.muted {
                    0.0
                } else {
                    track.jitter.level()
                },
                muted: track.muted,
                volume: track.volume,
            },
            None => PeerVoiceStatus {
                speaking: false,
                level: 0.0,
                muted: false,
                volume: 1.0,
            },
        }
    }

    pub fn all_peer_statuses(&self) -> BTreeMap<u8, PeerVoiceStatus> {
        self.peers
            .keys()
            .copied()
            .map(|id| (id, self.peer_status(id)))
            .collect()
    }
}

/// Smooth soft clipper that stays linear for `|x| <= 0.8` and asymptotically
/// approaches `+-1.0` without harsh digital wrap or hard clipping.
fn soft_clip(x: f32) -> f32 {
    if x.abs() <= 0.8 {
        x
    } else {
        x.signum() * (0.8 + 0.2 * ((x.abs() - 0.8) / 0.2).tanh())
    }
}

/// Stateful linear downsampler converting arbitrary host input rate + channels
/// into 16 kHz mono `i16` samples for capture.
#[derive(Clone, Debug)]
pub struct CaptureDownsampler {
    src_rate_hz: u32,
    channels: usize,
    phase: f64,
    prev_sample: f32,
    has_prev: bool,
}

impl CaptureDownsampler {
    pub fn new(src_rate_hz: u32, channels: u16) -> Self {
        Self {
            src_rate_hz: src_rate_hz.max(1),
            channels: usize::from(channels.max(1)),
            phase: 0.0,
            prev_sample: 0.0,
            has_prev: false,
        }
    }

    /// Push interleaved host `f32` frames (`-1.0..=1.0`) and append 16 kHz mono
    /// `i16` samples into `out`.
    pub fn push_interleaved_f32(&mut self, interleaved: &[f32], out: &mut Vec<i16>) {
        self.push_interleaved_f32_each(interleaved, |sample| out.push(sample));
    }

    /// Push interleaved host `f32` frames (`-1.0..=1.0`) and emit each
    /// resampled 16 kHz mono `i16` sample directly to `emit` without heap
    /// allocation (safe for real-time audio callbacks).
    pub fn push_interleaved_f32_each(
        &mut self,
        interleaved: &[f32],
        mut emit: impl FnMut(i16),
    ) {
        let step = f64::from(self.src_rate_hz) / f64::from(VOICE_SAMPLE_RATE_HZ);
        let frames = interleaved.len() / self.channels;
        if frames == 0 {
            return;
        }
        let inv_ch = 1.0 / self.channels as f32;
        for f in 0..frames {
            let base = f * self.channels;
            let mut mono = 0.0f32;
            for c in 0..self.channels {
                mono += interleaved[base + c];
            }
            mono = (mono * inv_ch).clamp(-1.0, 1.0);

            if !self.has_prev {
                self.prev_sample = mono;
                self.has_prev = true;
                continue;
            }

            while self.phase < 1.0 {
                let frac = self.phase as f32;
                let sample = self.prev_sample + (mono - self.prev_sample) * frac;
                emit((sample * f32::from(i16::MAX)).round() as i16);
                self.phase += step;
            }
            self.phase -= 1.0;
            self.prev_sample = mono;
        }
    }
}

/// Stateful linear upsampler converting 16 kHz mono `f32` samples into an
/// arbitrary host `cpal` output rate without heap allocations in the callback.
#[derive(Clone, Debug)]
pub struct PlayoutUpsampler {
    step: f64,
    phase: f64,
    cur: f32,
    next: f32,
    primed: bool,
}

impl PlayoutUpsampler {
    pub fn new(dst_rate_hz: u32) -> Self {
        Self {
            step: f64::from(VOICE_SAMPLE_RATE_HZ) / f64::from(dst_rate_hz.max(1)),
            phase: 0.0,
            cur: 0.0,
            next: 0.0,
            primed: false,
        }
    }

    /// Fill `dst` (interleaved `channels` per frame) by pulling 16 kHz mono
    /// samples from `pull_sample`.
    pub fn render_interleaved(
        &mut self,
        dst: &mut [f32],
        channels: usize,
        mut pull_sample: impl FnMut() -> Option<f32>,
    ) {
        let channels = channels.max(1);
        for frame in dst.chunks_exact_mut(channels) {
            if !self.primed {
                let Some(first) = pull_sample() else {
                    frame.fill(0.0);
                    continue;
                };
                self.cur = first;
                self.next = pull_sample().unwrap_or(first);
                self.phase = 0.0;
                self.primed = true;
            }

            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.cur = self.next;
                match pull_sample() {
                    Some(sample) => self.next = sample,
                    None => {
                        self.next = 0.0;
                        if self.cur.abs() < 1e-5 {
                            self.primed = false;
                            self.cur = 0.0;
                            self.phase = 0.0;
                            break;
                        }
                    }
                }
            }

            let sample = if self.primed {
                self.cur + (self.next - self.cur) * (self.phase as f32)
            } else {
                0.0
            };
            self.phase += self.step;
            frame.fill(sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_peer_mute_and_volume_isolate_each_peer_and_deafen_silences_all() {
        let mut mixer = VoiceMixer::new();
        let a = [8_000i16; VOICE_FRAME_SAMPLES];
        let b = [4_000i16; VOICE_FRAME_SAMPLES];

        // Prime both peers (2 frames each).
        for seq in 0..2 {
            mixer.push_decoded(1, seq, a);
            mixer.push_decoded(2, seq, b);
        }
        assert!(mixer.peer_status(1).speaking);
        assert!(mixer.peer_status(2).speaking);

        // Mute peer 1 -> only peer 2 audible.
        mixer.set_peer_muted(1, true);
        assert!(!mixer.peer_status(1).speaking);
        assert!(mixer.peer_status(2).speaking);
        let out = mixer.mix_frame();
        let expected_b = 4_000.0 / 32767.0;
        assert!((out[0] - expected_b).abs() < 1e-4);

        // Raise peer 2 volume to 2.0x.
        mixer.set_peer_volume(2, 2.0);
        let out = mixer.mix_frame();
        assert!((out[0] - expected_b * 2.0).abs() < 1e-4);

        // Deafen silences everything.
        mixer.push_decoded(2, 2, b);
        mixer.push_decoded(2, 3, b);
        mixer.set_deafened(true);
        assert!(!mixer.peer_status(2).speaking);
        let out = mixer.mix_frame();
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn downsampler_and_upsampler_preserve_dc_and_ratio() {
        let mut down = CaptureDownsampler::new(48_000, 2);
        let input = vec![0.5f32; 480 * 2]; // 10 ms stereo at 48 kHz
        let mut mono_16k = Vec::new();
        down.push_interleaved_f32(&input, &mut mono_16k);
        assert!((155..=165).contains(&mono_16k.len()), "got {}", mono_16k.len());
        assert!((mono_16k[10] - 16_384).abs() <= 2);

        let mut up = PlayoutUpsampler::new(48_000);
        let mut idx = 0usize;
        let mut out = vec![0.0f32; 480 * 2];
        up.render_interleaved(&mut out, 2, || {
            let s = mono_16k.get(idx).map(|&v| f32::from(v) / 32767.0);
            idx += 1;
            s
        });
        assert!((out[20] - 0.5).abs() < 0.01);
        assert_eq!(out[20], out[21]);
    }
}
